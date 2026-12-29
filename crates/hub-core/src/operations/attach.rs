//! What an Instance attaches: databases under a key prefix and one websocket app (`instance:database:add`,
//! `instance:database:remove`, `instance:websocket:add`, `instance:websocket:remove`).
//!
//! The keys follow Orbit's `DatabaseConnectionEnvProjection` and `WebSocketAppEnvProjection`; the stored values are the
//! Instance's `environment`, as Orbit's `InstanceEnvironmentStore`. Orbit stores and leaves the file to `env:sync`; slice
//! 2 writes `.env` at once, so each change is a short Operation: the node runs `instance.connection_environment` (the
//! container's access to its servers, the keys in `.env`, the units restarted), then the Hub records the attachment
//! and the stored keys. A failed run records nothing, so the same call can run again.
//!
//! The container's access is the whole set after the change ([`access`]): one ACL rule per attached server (its address
//! and port), and for the websocket app the hosts line `reverb.<suffix>` and the authority that signed Reverb's listener.
//! A server on the Instance's own node is reached at the Instance bridge's address, one on another node at that node's
//! private address (Orbit reaches its servers over WireGuard). The stored values are those of the Instance's own node. The
//! worker of a split Instance is on another one, where a server on the Instance's node answers at its private address
//! ([`WorkerView`]).
//!
//! A server or listener on a node with strict access admits a consumer only once its firewall says so. The way opens with
//! `firewall::paths::open_access`, for which [`endpoint_nodes`] and [`listener_node`] name the node behind each endpoint.
//!
//! A production Instance's change lands in its live release container; with no release yet the node defers it, and the
//! first release takes the stored keys and the same access from its plan ([`current_access`]).

use crate::locks::{Claim, Key, ResourceKind};
use std::future::Future;
use std::net::Ipv4Addr;

use chrono::Utc;
use orbit_proto::action;
use orbit_proto::production::ReleaseRole;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{JobResult, db_err, require_online};
use crate::firewall::exposures::EndpointNode;
use crate::{
    AppState,
    db::{
        databases::{self as ddb, Database, Server},
        instances::{self as idb, Instance},
        node_services as nsdb,
        websockets::{self as wdb, App},
    },
    split_services,
};

/// Operation kinds.
pub mod kind {
    pub const DATABASE_ADD: &str = "instance.database_add";
    pub const DATABASE_REMOVE: &str = "instance.database_remove";
    pub const WEBSOCKET_ADD: &str = "instance.websocket_add";
    pub const WEBSOCKET_REMOVE: &str = "instance.websocket_remove";
    pub const ALL: [&str; 4] = [
        DATABASE_ADD,
        DATABASE_REMOVE,
        WEBSOCKET_ADD,
        WEBSOCKET_REMOVE,
    ];
}

/// Orbit's default key prefix.
pub const DEFAULT_PREFIX: &str = "DB";

/// The keys of one database attachment, after its prefix (Orbit's `DatabaseConnectionEnvProjection::Suffixes`).
pub const DATABASE_SUFFIXES: [&str; 6] = [
    "CONNECTION",
    "HOST",
    "PORT",
    "DATABASE",
    "USERNAME",
    "PASSWORD",
];

/// The keys of the websocket app (Orbit's `WebSocketAppEnvProjection::Keys`).
pub const REVERB_KEYS: [&str; 7] = [
    "BROADCAST_CONNECTION",
    "REVERB_APP_ID",
    "REVERB_APP_KEY",
    "REVERB_APP_SECRET",
    "REVERB_HOST",
    "REVERB_PORT",
    "REVERB_SCHEME",
];

/// Orbit's private Reverb listener port (`WebSocketFootprint::InstancePort`).
pub const REVERB_PORT: u16 = 8443;

/// Orbit's prefix rule: an uppercase letter, then up to 31 uppercase letters, digits or `_`.
pub fn valid_prefix(prefix: &str) -> bool {
    let b = prefix.as_bytes();
    (1..=32).contains(&b.len())
        && b[0].is_ascii_uppercase()
        && b.iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || *c == b'_')
}

/// The six keys of `prefix`.
pub fn database_keys(prefix: &str) -> Vec<String> {
    DATABASE_SUFFIXES
        .iter()
        .map(|s| format!("{prefix}_{s}"))
        .collect()
}

/// Where a container on `instance_node` reaches a server on `server_node`: the Instance bridge's address on the same
/// node, else the server node's private address. `None` when the server records neither.
pub fn server_address(
    instance_node: &str,
    server_node: &str,
    address: Option<&str>,
    bridge_address: Option<&str>,
) -> Option<Ipv4Addr> {
    let pick = match bridge_address {
        Some(bridge) if instance_node == server_node => bridge,
        _ => address?,
    };
    pick.parse().ok()
}

/// Resolves the selected network against addresses the server actually published.
pub async fn database_address(
    consumer: &str,
    server: &Server,
    network: ddb::Network,
) -> crate::db::Result<Option<Ipv4Addr>> {
    if network == ddb::Network::Wireguard {
        return Ok(server_address(
            consumer,
            &server.node,
            server.address.as_deref(),
            server.bridge_address.as_deref(),
        ));
    }
    let from = crate::db::get_node(consumer).await?;
    let to = crate::db::get_node(&server.node).await?;
    Ok(crate::lan::peer(
        from.as_ref().and_then(|n| n.lan_ip.as_deref()),
        to.as_ref().and_then(|n| n.lan_ip.as_deref()),
    )
    .filter(|ip| {
        server
            .lan_address
            .as_deref()
            .and_then(|address| address.parse().ok())
            == Some(*ip)
    }))
}

/// A PostgreSQL database's keys under `prefix` (Orbit's projection for pgsql), with the server at `host`. The password
/// is a secret.
pub fn database_values(
    prefix: &str,
    d: &Database,
    server: &Server,
    host: Ipv4Addr,
) -> Map<String, Value> {
    let values = [
        ("CONNECTION", d.driver.clone()),
        ("HOST", host.to_string()),
        ("PORT", server.port.to_string()),
        ("DATABASE", d.database.clone()),
        ("USERNAME", d.username.clone()),
        ("PASSWORD", d.password.as_str().to_owned()),
    ];
    values
        .into_iter()
        .map(|(s, v)| (format!("{prefix}_{s}"), Value::from(v)))
        .collect()
}

/// Prefer the Instance's own websocket listener, then the first listener by name.
pub fn listener_for<'a>(
    instance_node: &str,
    records: &'a [wdb::NodeRecord],
) -> Option<&'a wdb::NodeRecord> {
    records
        .iter()
        .find(|r| r.node == instance_node)
        .or_else(|| records.first())
}

/// Where a container with `env` dials the database under `prefix`.
fn database_endpoint(env: &Map<String, Value>, prefix: &str) -> Option<(Ipv4Addr, u16)> {
    let value = |field: &str| env.get(&format!("{prefix}_{field}"))?.as_str();
    Some((value("HOST")?.parse().ok()?, value("PORT")?.parse().ok()?))
}

/// The container's access after a change: an ACL rule for each database attachment (its stored `<PREFIX>_HOST` and
/// `<PREFIX>_PORT` in `env`) and, with a websocket app, for Reverb's listener, with its hosts line. The container trusts
/// the listener's certificate through the Fleet Root CA its image carries.
pub fn access(
    instance_node: &str,
    prefixes: &[String],
    env: &Map<String, Value>,
    listener: Option<&wdb::NodeRecord>,
    suffix: &str,
    services: &[nsdb::Target],
) -> Value {
    let mut endpoints: Vec<Value> = prefixes
        .iter()
        .filter_map(|p| database_endpoint(env, p))
        .map(|(host, port)| json!({"address": host.to_string(), "port": port}))
        .collect();
    let mut hosts = Vec::new();
    if let Some(l) = listener
        && let Some(address) = server_address(
            instance_node,
            &l.node,
            Some(&l.address),
            l.bridge_address.as_deref(),
        )
    {
        endpoints.push(json!({"address": address.to_string(), "port": REVERB_PORT}));
        hosts.push(json!({"address": address.to_string(), "name": format!("reverb.{suffix}")}));
    }
    endpoints.extend(
        services
            .iter()
            .map(|s| json!({"address": s.address, "port": s.port})),
    );
    endpoints.sort_by_key(Value::to_string);
    endpoints.dedup();
    json!({"endpoints": endpoints, "hosts": hosts})
}

/// The Instance's whole access from what it has attached now ([`access`]): what each of its release containers gets.
pub async fn current_access(i: &Instance, suffix: &str) -> crate::db::Result<Value> {
    current_access_with_services(i, suffix, &nsdb::list(i.id).await?).await
}

/// How the containers on an Instance's worker node reach the database servers whose hosts the Instance stores for its own
/// node. Only a server on that node differs, stored at its bridge address, which leads nowhere from the worker. Every other one,
/// also on the worker's node itself, keeps the private address: the live and the retained release have it in their `.env`, and
/// they share one ACL with the next one.
struct WorkerView {
    /// The bridge address and port of each server on the Instance's node, and its private address.
    hosts: Vec<(String, i64, String)>,
}

impl WorkerView {
    async fn load(node: &str, worker_node: &str) -> crate::db::Result<Self> {
        let mut hosts = Vec::new();
        if node == worker_node {
            return Ok(Self { hosts });
        }
        for server in ddb::list_servers_on_node(node).await? {
            if let (Some(bridge), Some(address)) = (server.bridge_address, server.address) {
                hosts.push((bridge, server.port, address));
            }
        }
        Ok(Self { hosts })
    }

    fn host(&self, host: &str, port: i64) -> Option<&str> {
        let mut hosts = self.hosts.iter();
        let found = hosts.find(|(stored, at, _)| stored == host && *at == port);
        found.map(|(_, _, there)| there.as_str())
    }

    /// `env` with the host of the database under each of `prefixes` as the worker reaches it.
    fn environment<'a>(
        &self,
        env: &Map<String, Value>,
        prefixes: impl IntoIterator<Item = &'a str>,
    ) -> Map<String, Value> {
        let mut out = env.clone();
        for prefix in prefixes {
            let value = |field: &str| env.get(&format!("{prefix}_{field}"))?.as_str();
            let port = value("PORT").and_then(|port| port.parse().ok());
            if let Some(there) = value("HOST").zip(port).and_then(|(h, p)| self.host(h, p)) {
                out.insert(format!("{prefix}_HOST"), json!(there));
            }
        }
        out
    }

    /// `access`, rendered for the Instance's node, with each database endpoint as the worker reaches it.
    fn access(&self, mut access: Value) -> Value {
        if let Some(endpoints) = access["endpoints"].as_array_mut() {
            for endpoint in endpoints.iter_mut() {
                let port = endpoint["port"].as_i64();
                let at = endpoint["address"].as_str().zip(port);
                if let Some(there) = at.and_then(|(host, port)| self.host(host, port)) {
                    endpoint["address"] = json!(there);
                }
            }
            endpoints.sort_by_key(Value::to_string);
            endpoints.dedup();
        }
        access
    }
}

/// The Instance's stored `.env` values as its containers on `node` need them: its own node, or that of its worker.
pub async fn environment_on(i: &Instance, node: &str) -> crate::db::Result<Map<String, Value>> {
    if node == i.node {
        return Ok(i.environment.clone());
    }
    let targets = ddb::targets(i.id).await?;
    let view = WorkerView::load(&i.node, node).await?;
    Ok(view.environment(&i.environment, targets.iter().map(|t| t.prefix.as_str())))
}

/// The Instance's whole access computed for a specific target node (`i.node` or `worker_node`).
pub async fn current_access_for_node(
    i: &Instance,
    target_node: &str,
    suffix: &str,
) -> crate::db::Result<Value> {
    let services = nsdb::list(i.id).await?;
    let prefixes: Vec<String> = ddb::targets(i.id)
        .await?
        .into_iter()
        .map(|t| t.prefix)
        .collect();
    let records = match wdb::target(i.id).await? {
        Some(_) => wdb::node_records().await?,
        None => Vec::new(),
    };
    Ok(access(
        target_node,
        &prefixes,
        &environment_on(i, target_node).await?,
        listener_for(target_node, &records),
        suffix,
        &services,
    ))
}

pub async fn current_access_with_services(
    i: &Instance,
    suffix: &str,
    services: &[nsdb::Target],
) -> crate::db::Result<Value> {
    let prefixes: Vec<String> = ddb::targets(i.id)
        .await?
        .into_iter()
        .map(|t| t.prefix)
        .collect();
    let records = match wdb::target(i.id).await? {
        Some(_) => wdb::node_records().await?,
        None => Vec::new(),
    };
    Ok(access(
        &i.node,
        &prefixes,
        &i.environment,
        listener_for(&i.node, &records),
        suffix,
        services,
    ))
}

/// Why an Instance's `.env` and network access cannot be rendered for a destination node.
#[derive(Debug)]
pub enum NodeRenderError {
    Database(laravel::Error),
    NetworkUnavailable(String),
    WebsocketUnavailable(String),
    ServiceUnavailable,
}

impl NodeRenderError {
    pub fn into_api_error(self) -> crate::api::ApiError {
        match self {
            Self::Database(err) => err.into(),
            Self::NetworkUnavailable(msg) => crate::api::ApiError::new(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "database.network_unavailable",
                msg,
            ),
            Self::ServiceUnavailable => crate::api::ApiError::conflict(
                "instance.node_service_transfer_conflict",
                "Detach services whose current endpoints are unreachable from the transfer destination.",
            ),
            Self::WebsocketUnavailable(msg) => {
                crate::api::ApiError::conflict("websocket.runtime_unavailable", msg)
            }
        }
    }

    pub fn into_op_error(self) -> super::JobError {
        match self {
            Self::Database(err) => db_err(err).into(),
            Self::NetworkUnavailable(msg) => {
                super::JobError::coded("database.network_unavailable", msg)
            }
            Self::ServiceUnavailable => super::JobError::coded(
                "instance.node_service_transfer_conflict",
                "A Node service endpoint is unreachable from the transfer destination.",
            ),
            Self::WebsocketUnavailable(msg) => {
                super::JobError::coded("websocket.runtime_unavailable", msg)
            }
        }
    }
}

/// Re-renders the Instance's stored `.env` values and whole container network access (`endpoints`, `hosts`)
/// for `target_node` (`php:NativeInstanceTransferIntent.php:33-52`). Each attached database's host becomes the bridge
/// address when `target_node` runs its server, else the server's private address; an attached websocket app picks the
/// listener for `target_node`.
pub async fn for_node(
    i: &Instance,
    target_node: &str,
    suffix: &str,
) -> Result<(Map<String, Value>, Value), NodeRenderError> {
    let mut env = i.environment.clone();
    let targets = ddb::targets(i.id)
        .await
        .map_err(NodeRenderError::Database)?;
    let mut prefixes = Vec::with_capacity(targets.len());
    for t in targets {
        let server = ddb::get_server_by_id(t.database.server_id)
            .await
            .map_err(NodeRenderError::Database)?
            .ok_or_else(|| {
                NodeRenderError::NetworkUnavailable(format!(
                    "database {} has no server",
                    t.database.slug
                ))
            })?;
        let host = database_address(target_node, &server, t.network)
            .await
            .map_err(NodeRenderError::Database)?
            .ok_or_else(|| {
                NodeRenderError::NetworkUnavailable(format!(
                    "database server {} records no address node {target_node} can reach",
                    server.slug
                ))
            })?;
        env.extend(database_values(&t.prefix, &t.database, &server, host));
        prefixes.push(t.prefix);
    }
    let ws = wdb::target(i.id).await.map_err(NodeRenderError::Database)?;
    let records = match &ws {
        Some(_) => wdb::node_records()
            .await
            .map_err(NodeRenderError::Database)?,
        None => Vec::new(),
    };
    let listener = if let Some(app) = &ws {
        let l = listener_for(target_node, &records).ok_or_else(|| {
            NodeRenderError::WebsocketUnavailable(format!(
                "no active websocket listener for app {}",
                app.name
            ))
        })?;
        env.extend(reverb_values(app, suffix));
        Some(l)
    } else {
        None
    };
    let services = nsdb::list(i.id).await.map_err(NodeRenderError::Database)?;
    if target_node != i.node && !services.is_empty() {
        let consumer = crate::db::get_node(target_node)
            .await
            .map_err(NodeRenderError::Database)?;
        for service in &services {
            if service.node == i.node || service.node == target_node {
                return Err(NodeRenderError::ServiceUnavailable);
            }
            let host = crate::db::get_node(&service.node)
                .await
                .map_err(NodeRenderError::Database)?;
            let wireguard = host
                .as_ref()
                .and_then(|node| node.wireguard_ip.as_deref())
                .and_then(|ip| ip.parse().ok());
            let lan = crate::lan::peer(
                consumer.as_ref().and_then(|node| node.lan_ip.as_deref()),
                host.as_ref().and_then(|node| node.lan_ip.as_deref()),
            );
            if wireguard != Some(service.address) && lan != Some(service.address) {
                return Err(NodeRenderError::ServiceUnavailable);
            }
        }
    }
    let access = access(target_node, &prefixes, &env, listener, suffix, &services);
    Ok((env, access))
}

/// The websocket app's keys (Orbit's projection without `--public`): Reverb's private listener `reverb.<suffix>:8443`
/// over https. The secret is a secret.
pub fn reverb_values(app: &App, suffix: &str) -> Map<String, Value> {
    let values = [
        ("BROADCAST_CONNECTION", "reverb".to_owned()),
        ("REVERB_APP_ID", app.app_id.clone()),
        ("REVERB_APP_KEY", app.key.clone()),
        ("REVERB_APP_SECRET", app.secret.as_str().to_owned()),
        ("REVERB_HOST", format!("reverb.{suffix}")),
        ("REVERB_PORT", REVERB_PORT.to_string()),
        ("REVERB_SCHEME", "https".to_owned()),
    ];
    values
        .into_iter()
        .map(|(k, v)| (k.to_owned(), Value::from(v)))
        .collect()
}

/// The stored keys an add would change (Orbit's `driftedKeys` that are already stored), sorted. Without `replace` such
/// an add is refused.
pub fn conflicts(stored: &Map<String, Value>, values: &Map<String, Value>) -> Vec<String> {
    values
        .iter()
        .filter(|(k, v)| stored.get(*k).is_some_and(|s| s != *v))
        .map(|(k, _)| k.clone())
        .collect()
}

/// Whether every value is already stored.
pub fn stored(stored: &Map<String, Value>, values: &Map<String, Value>) -> bool {
    values.iter().all(|(k, v)| stored.get(k) == Some(v))
}

/// The SHA-256 of a `.env` line `KEY=value`: how the node finds the line Orbit wrote without the value.
pub fn fingerprint(key: &str, rendered: &str) -> String {
    Sha256::digest(format!("{key}={rendered}").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// One change to an Instance's attachments, as the node carries it out.
pub struct Change {
    pub instance_id: i64,
    pub node: String,
    /// A production Instance: the change lands in its live release.
    pub production: bool,
    /// The application folder, which holds `.env`.
    pub application: String,
    /// Keys to write and store. Secrets.
    pub set: Map<String, Value>,
    /// Keys to remove from the store and, where Orbit wrote them, from `.env`.
    pub forget: Vec<String>,
    /// The container's whole access after the change ([`access`]).
    pub access: Value,
    /// When true, asks the agent to clear `boot.autostart=false` on a running development default that became exempt
    /// (for example when a Node service target is attached).
    pub restore_autostart: bool,
}

/// The nodes behind the endpoints that the Instance's databases and services on record give its containers on `consumer`
/// ([`current_access_for_node`]).
pub async fn endpoint_nodes(i: &Instance, consumer: &str) -> crate::db::Result<Vec<EndpointNode>> {
    let env = environment_on(i, consumer).await?;
    let mut nodes = Vec::new();
    for target in ddb::targets(i.id).await? {
        let server = ddb::get_server_by_id(target.database.server_id).await?;
        let dialed = database_endpoint(&env, &target.prefix);
        nodes.extend(
            server
                .zip(dialed)
                .map(|(server, at)| server_nodes(&server, at)),
        );
    }
    let services = nsdb::list(i.id).await?;
    nodes.extend(services.iter().map(service_node));
    Ok(nodes)
}

/// The node of a database server, at the host and port that a container dials for it. That host is not always an address the
/// server has: the container keeps the one from its attachment when the server's node gets another. It still means this server,
/// and never whoever has the address now.
pub fn server_nodes(server: &Server, (host, port): (Ipv4Addr, u16)) -> EndpointNode {
    EndpointNode {
        node: server.node.clone(),
        address: host.to_string(),
        port,
    }
}

pub fn service_node(service: &nsdb::Target) -> EndpointNode {
    EndpointNode {
        node: service.node.clone(),
        address: service.address.to_string(),
        port: service.port,
    }
}

/// The node of the websocket listener that `access` gives a container on `consumer`. None without one, or when no record
/// tells which it is.
pub async fn listener_node(
    consumer: &str,
    access: &Value,
) -> crate::db::Result<Option<EndpointNode>> {
    let Some(address) = reverb_address(access) else {
        return Ok(None);
    };
    Ok(match listener_in(consumer, access).await? {
        wdb::Binding::To(node) => Some(EndpointNode {
            node,
            address: address.to_owned(),
            port: REVERB_PORT,
        }),
        _ => None,
    })
}

/// Where `access` has a container reach Reverb's listener.
fn reverb_address(access: &Value) -> Option<&str> {
    let mut hosts = access["hosts"].as_array()?.iter();
    let named = |host: &&Value| {
        let name = host["name"].as_str();
        name.is_some_and(|name| name.starts_with("reverb."))
    };
    hosts.find(named)?["address"].as_str()
}

/// The websocket listener that `access` gives a container on `node`. The access names only an address, so one that no single
/// listener on record has is unresolved.
async fn listener_in(node: &str, access: &Value) -> crate::db::Result<wdb::Binding> {
    let Some(address) = reverb_address(access) else {
        return Ok(wdb::Binding::None);
    };
    let is_at = |listener: &wdb::NodeRecord| {
        let bridge = listener.bridge_address.as_deref();
        let at = server_address(node, &listener.node, Some(&listener.address), bridge);
        at.is_some_and(|at| address == at.to_string())
    };
    // The one it picks comes first: two Clusters can have a listener at the same address.
    let active = wdb::node_records().await?;
    if let Some(picked) = listener_for(node, &active).filter(|picked| is_at(picked)) {
        return Ok(wdb::Binding::To(picked.node.clone()));
    }
    let mut there = wdb::every_node_record().await?;
    there.retain(is_at);
    Ok(match (there.pop(), there.is_empty()) {
        (Some(only), true) => wdb::Binding::To(only.node),
        _ => wdb::Binding::Unresolved,
    })
}

/// Records which websocket listener the container of `side` on `node` has, now that it took `access`.
pub async fn bind_listener(
    instance_id: i64,
    side: wdb::Side,
    node: &str,
    access: &Value,
) -> crate::db::Result<()> {
    wdb::bind(instance_id, side, &listener_in(node, access).await?).await
}

/// Records, before the order that carries it, that the container of `side` on `node` may take `access`. The order can be lost
/// after the node carried it out, and this Hub can stop before it knows.
pub async fn doubt_listener(
    instance_id: i64,
    side: wdb::Side,
    node: &str,
    access: &Value,
) -> crate::db::Result<()> {
    wdb::doubt(instance_id, side, &listener_in(node, access).await?).await
}

/// [`bind_listener`], for a node's `answer` to an order that carried `access`. A production Instance without a release has no
/// container yet, and so no listener.
async fn bind_answered(
    instance_id: i64,
    side: wdb::Side,
    node: &str,
    access: &Value,
    answer: &Value,
) -> crate::db::Result<()> {
    if answer["environment"]["status"] == "deferred" {
        return wdb::bind(instance_id, side, &wdb::Binding::None).await;
    }
    bind_listener(instance_id, side, node, access).await
}

/// Sends `instance.connection_environment` with `access` as the step `step`, for the container of `side` on `node`, and records
/// the listener it has then.
async fn send_access(
    state: &AppState,
    (instance_id, side): (i64, wdb::Side),
    node: &str,
    access: &Value,
    step: &str,
    params: Value,
) -> JobResult {
    let kind = action::INSTANCE_CONNECTION_ENVIRONMENT;
    let id = super::step_order_id(kind, step);
    doubt_listener(instance_id, side, node, access)
        .await
        .map_err(db_err)?;
    match super::send_order_receipt_outcome(state, node, kind, params, id).await? {
        super::OrderReceiptOutcome::Receipt(receipt) => {
            let answer = receipt.into_result()?;
            bind_answered(instance_id, side, node, access, &answer)
                .await
                .map_err(db_err)?;
            Ok(answer)
        }
        // The node says that it never started.
        super::OrderReceiptOutcome::FencedPreStart => {
            wdb::keep(instance_id, side).await.map_err(db_err)?;
            Err(orbit_proto::rpc::cancelled())
        }
    }
}

/// Gives the worker's live release the access that the Instance has now, and records its listener. For a release that comes back
/// with the access of its own time.
pub async fn refresh_worker(
    state: &AppState,
    i: &Instance,
    worker_node: &str,
    step: &str,
) -> Result<(), super::JobError> {
    let access = current_access_for_node(i, worker_node, &state.domain_suffix)
        .await
        .map_err(db_err)?;
    let change = access_only(i, access).await?;
    let params = change.params_for(&i.environment, &change.access, Some(ReleaseRole::Worker));
    let worker = (i.id, wdb::Side::Worker);
    send_access(state, worker, worker_node, &change.access, step, params)
        .await
        .map(drop)
}

/// A change of the Instance that sets its `access` and leaves its environment alone.
async fn access_only(i: &Instance, access: Value) -> Result<Change, super::JobError> {
    let application = super::instances::application_of(i.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("Instance {} has no Project", i.id))?;
    Ok(Change {
        instance_id: i.id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set: Map::new(),
        forget: Vec::new(),
        access,
        restore_autostart: false,
    })
}

impl Change {
    /// The node's params. Values to remove travel as fingerprints only.
    fn params(&self, stored: &Map<String, Value>) -> Value {
        self.params_for(stored, &self.access, None)
    }

    fn params_for(
        &self,
        stored: &Map<String, Value>,
        access: &Value,
        role: Option<ReleaseRole>,
    ) -> Value {
        self.params_with(&self.set, stored, access, role)
    }

    /// The params of the worker's order: the values to write, and those it has, as `view` gives them to it. `targets` are the
    /// attachments on record, before the change.
    fn worker_params(
        &self,
        view: &WorkerView,
        targets: &[ddb::Target],
        stored: &Map<String, Value>,
        access: &Value,
    ) -> Value {
        let mut after = stored.clone();
        after.extend(self.set.clone());
        let written = self.set.keys().filter_map(|key| key.strip_suffix("_HOST"));
        let after = view.environment(&after, written);
        let set = after
            .into_iter()
            .filter(|(key, _)| self.set.contains_key(key));
        let had = view.environment(stored, targets.iter().map(|t| t.prefix.as_str()));
        self.params_with(&set.collect(), &had, access, Some(ReleaseRole::Worker))
    }

    fn params_with(
        &self,
        set: &Map<String, Value>,
        stored: &Map<String, Value>,
        access: &Value,
        role: Option<ReleaseRole>,
    ) -> Value {
        let set: Vec<Value> = set
            .iter()
            .map(|(k, v)| json!({"key": k, "value": super::instances::render_value(v)}))
            .collect();
        let remove: Vec<Value> = self
            .forget
            .iter()
            .filter_map(|k| stored.get(k).map(|v| (k, v)))
            .map(|(k, v)| json!({"key": k, "fingerprint": fingerprint(k, &super::instances::render_value(v))}))
            .collect();
        let mut params = json!({
            "instance_id": self.instance_id,
            "application": self.application,
            "environment": {"set": set, "remove": remove},
            "access": access,
        });
        if self.production {
            params["flavor"] = json!("production");
        }
        if let Some(role) = role {
            params["role"] = json!(role);
        }
        if !self.production && self.restore_autostart {
            params["restore_autostart"] = json!(true);
        }
        params
    }
}

/// Adapts a web-side `Access` document to `worker_node`: preserves all database and node-service
/// endpoints while substituting `worker_node`'s preferred Reverb listener if `reverb.<suffix>` is present.
async fn worker_access_from(
    worker_node: &str,
    web_base_access: &Value,
    suffix: &str,
) -> Result<Value, super::JobError> {
    let reverb_host = format!("reverb.{suffix}");
    let old_reverb_addr = web_base_access
        .get("hosts")
        .and_then(Value::as_array)
        .and_then(|hosts| {
            hosts.iter().find_map(|h| {
                (h.get("name").and_then(Value::as_str) == Some(reverb_host.as_str()))
                    .then(|| h.get("address").and_then(Value::as_str).map(str::to_owned))
                    .flatten()
            })
        });
    let Some(old_addr) = old_reverb_addr else {
        return Ok(web_base_access.clone());
    };
    let records = wdb::node_records().await.map_err(db_err)?;
    let Some(listener) = listener_for(worker_node, &records) else {
        return Ok(web_base_access.clone());
    };
    let Some(new_addr) = server_address(
        worker_node,
        &listener.node,
        Some(&listener.address),
        listener.bridge_address.as_deref(),
    ) else {
        return Ok(web_base_access.clone());
    };
    let new_addr_str = new_addr.to_string();
    if new_addr_str == old_addr {
        return Ok(web_base_access.clone());
    }
    let mut out = web_base_access.clone();
    if let Some(obj) = out.as_object_mut() {
        let mut endpoints: Vec<Value> = obj
            .get("endpoints")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|e| {
                !(e.get("address").and_then(Value::as_str) == Some(old_addr.as_str())
                    && e.get("port").and_then(Value::as_u64) == Some(u64::from(REVERB_PORT)))
            })
            .collect();
        endpoints.push(json!({"address": new_addr_str, "port": REVERB_PORT}));
        endpoints.sort_by_key(Value::to_string);
        endpoints.dedup();
        obj.insert("endpoints".into(), Value::Array(endpoints));

        let mut hosts: Vec<Value> = obj
            .get("hosts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|h| h.get("name").and_then(Value::as_str) != Some(reverb_host.as_str()))
            .collect();
        hosts.push(json!({"address": new_addr_str, "name": reverb_host}));
        hosts.sort_by_key(Value::to_string);
        hosts.dedup();
        obj.insert("hosts".into(), Value::Array(hosts));
    }
    Ok(out)
}

/// Preserves a live split Instance's web-side SSR/Nightwatch `Access` (worker host + proxy
/// endpoints) whenever an attachment change updates `Access` on web `i.node`.
async fn web_access_with_split_services(
    state: &AppState,
    i: &Instance,
    worker_node: &str,
    base_access: Value,
    read_step: &str,
) -> Result<Value, super::JobError> {
    if i.release_live.is_none() {
        return Ok(base_access);
    }
    let peers = split_services::resolve_split_peers(&i.node, worker_node).await?;
    let exposed =
        split_services::read_worker_exposed_services(state, i.id, worker_node, Some(read_step))
            .await?;
    Ok(split_services::merge_web_access(
        base_access,
        i.id,
        &state.domain_suffix,
        peers.worker_peer_v4,
        &exposed,
    ))
}

/// Retargets an attached Instance's network access without rewriting its app credentials: its web and its worker side each
/// take the one of `listeners` that they pick.
pub async fn rebind_websocket(
    state: &AppState,
    i: &Instance,
    listeners: &[wdb::NodeRecord],
    step: &str,
) -> JobResult {
    require_online(state, &i.node).await?;
    let prefixes: Vec<_> = ddb::targets(i.id)
        .await
        .map_err(db_err)?
        .into_iter()
        .map(|target| target.prefix)
        .collect();
    let services = nsdb::list(i.id).await.map_err(db_err)?;
    let access_on = async |node: &str| {
        let env = environment_on(i, node).await.map_err(db_err)?;
        Ok::<_, super::JobError>(access(
            node,
            &prefixes,
            &env,
            listener_for(node, listeners),
            &state.domain_suffix,
            &services,
        ))
    };
    let change = access_only(i, access_on(&i.node).await?).await?;
    let (web, worker) = ((i.id, wdb::Side::Web), (i.id, wdb::Side::Worker));
    if let Some(worker_node) = i.worker_node.as_deref() {
        require_online(state, worker_node).await?;
        let read_step = format!("{step}-worker-read");
        let web_access = web_access_with_split_services(
            state,
            i,
            worker_node,
            change.access.clone(),
            &read_step,
        )
        .await?;
        let worker_access = access_on(worker_node).await?;
        let web_params = change.params_for(&i.environment, &web_access, Some(ReleaseRole::Web));
        let web_step = format!("{step}-web");
        let web_out = send_access(state, web, &i.node, &web_access, &web_step, web_params).await?;
        let worker_params =
            change.params_for(&i.environment, &worker_access, Some(ReleaseRole::Worker));
        let worker_step = format!("{step}-worker");
        send_access(
            state,
            worker,
            worker_node,
            &worker_access,
            &worker_step,
            worker_params,
        )
        .await?;
        return Ok(web_out);
    }
    let params = change.params(&i.environment);
    send_access(state, web, &i.node, &change.access, step, params).await
}

/// Runs the change on the node, then records it with `record` and stores the keys in one transaction. Answers the node's
/// report (key names only) under `node` and `summary` beside it.
pub async fn run<R>(
    state: AppState,
    change: Change,
    summary: Value,
    record: impl FnOnce() -> R + Send,
) -> JobResult
where
    R: Future<Output = crate::db::Result<()>> + Send,
{
    let step = format!("instance-{}", change.instance_id);
    run_step(state, change, summary, &step, record).await
}

/// Renders an attached Instance's `.env` keys and whole container access again for its own node from what it attaches
/// now, and has its node apply them as [`run`] does, with the orders named after `step`: a database server it attaches
/// moved to another node (`database:server:transfer`), so each attached database's host is the server's new address.
/// Only keys whose value changed are written and stored. Answers as [`run`].
pub async fn rerender(state: &AppState, instance_id: i64, step: &str) -> JobResult {
    let i = idb::get(instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {instance_id} was removed"))?;
    let (env, access) = for_node(&i, &i.node, &state.domain_suffix)
        .await
        .map_err(NodeRenderError::into_op_error)?;
    let set: Map<String, Value> = env
        .into_iter()
        .filter(|(k, v)| i.environment.get(k) != Some(v))
        .collect();
    let application = super::instances::application_of(i.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("Instance {} has no Project", i.id))?;
    let change = Change {
        instance_id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set,
        forget: Vec::new(),
        access,
        restore_autostart: false,
    };
    let summary = json!({"instance_id": instance_id});
    run_step(state.clone(), change, summary, step, || async { Ok(()) }).await
}

/// [`run`] with the orders named after `step`.
async fn run_step<R>(
    state: AppState,
    change: Change,
    summary: Value,
    step: &str,
    record: impl FnOnce() -> R + Send,
) -> JobResult
where
    R: Future<Output = crate::db::Result<()>> + Send,
{
    require_online(&state, &change.node).await?;
    let current = idb::get(change.instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {} was removed", change.instance_id))?;
    let web_node = change.node.clone();
    let id = change.instance_id;
    let (out, web_access, worker) = if let Some(worker_node) = current.worker_node.as_deref() {
        require_online(&state, worker_node).await?;
        let read_step = format!("{step}-worker-read");
        let web_access = web_access_with_split_services(
            &state,
            &current,
            worker_node,
            change.access.clone(),
            &read_step,
        )
        .await?;
        let view = WorkerView::load(&change.node, worker_node)
            .await
            .map_err(db_err)?;
        let worker_access = view.access(change.access.clone());
        let worker_access =
            worker_access_from(worker_node, &worker_access, &state.domain_suffix).await?;
        let targets = ddb::targets(id).await.map_err(db_err)?;
        let web_step = format!("{step}-web");
        let worker_step = format!("{step}-worker");
        let web_out = send_access(
            &state,
            (id, wdb::Side::Web),
            &change.node,
            &web_access,
            &web_step,
            change.params_for(&current.environment, &web_access, Some(ReleaseRole::Web)),
        )
        .await?;
        let worker_out = send_access(
            &state,
            (id, wdb::Side::Worker),
            worker_node,
            &worker_access,
            &worker_step,
            change.worker_params(&view, &targets, &current.environment, &worker_access),
        )
        .await?;
        let worker = (worker_node.to_owned(), worker_access, worker_out);
        (web_out, web_access, Some(worker))
    } else {
        let out = send_access(
            &state,
            (id, wdb::Side::Web),
            &change.node,
            &change.access,
            step,
            change.params(&current.environment),
        )
        .await?;
        (out, change.access.clone(), None)
    };
    let env = crate::db::transaction(async |_| {
        let mut env = idb::get(change.instance_id)
            .await?
            .ok_or_else(|| {
                laravel::Error::msg(format!("instance {} was removed", change.instance_id))
            })?
            .environment;
        for key in &change.forget {
            env.remove(key);
        }
        env.extend(change.set);
        record().await?;
        bind_answered(id, wdb::Side::Web, &web_node, &web_access, &out).await?;
        if let Some((node, access, answer)) = &worker {
            bind_answered(id, wdb::Side::Worker, node, access, answer).await?;
        }
        idb::set_environment(change.instance_id, &env, Utc::now()).await?;
        Ok(env)
    })
    .await
    .map_err(db_err)?;
    let mut result = summary;
    result["key_count"] = json!(env.len());
    let changed_of = |report: &Value| {
        matches!(
            report["environment"]["status"].as_str(),
            Some("changed" | "deferred")
        ) || report["access"]["changed"] == true
    };
    // `deferred`: no release serves yet, so the stored keys are the change.
    result["changed"] = json!(
        changed_of(&out)
            || worker
                .as_ref()
                .is_some_and(|(.., answer)| changed_of(answer))
    );
    result["node"] = out;
    if let Some((.., worker)) = worker {
        result["worker"] = worker;
    }
    Ok(result)
}

/// Holds one app name through its attachment or credential change.
pub async fn lock_websocket_app(state: &AppState, name: &str) -> Claim {
    state
        .locks
        .claim([Key::new(ResourceKind::WebsocketApp, name)], None)
        .await
        .expect("an app lock without a timeout cannot expire")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn database() -> (Database, Server) {
        let now = Utc::now();
        (
            Database {
                id: 1,
                slug: "shop-dev".into(),
                driver: "pgsql".into(),
                server_id: 1,
                owner_instance_id: None,
                database: "shop_dev".into(),
                locale: None,
                username: "shop_dev".into(),
                password: crate::db::encrypt("pw".to_owned()).await.unwrap(),
                status: "active".into(),
                created_at: now,
                updated_at: now,
                acl_rules: None,
                test_database: None,
                test_processes: None,
            },
            Server {
                id: 1,
                slug: "pg".into(),
                driver: "pgsql".into(),
                node: "dev".into(),
                tag: "18".into(),
                port: 5433,
                status: "active".into(),
                address: Some("10.0.0.7".into()),
                bridge_address: Some("10.253.0.1".into()),
                lan_address: None,
                created_at: now,
                updated_at: now,
            },
        )
    }

    #[test]
    fn prefixes_follow_orbit() {
        for ok in [
            "DB",
            "REPORTING",
            "FOOD_CATALOG",
            &format!("A{}", "B".repeat(31)),
        ] {
            assert!(valid_prefix(ok), "{ok}");
        }
        for bad in [
            "",
            "db",
            "1DB",
            "_DB",
            "D-B",
            &format!("A{}", "B".repeat(32)),
        ] {
            assert!(!valid_prefix(bad), "{bad}");
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn database_keys_name_the_server_address_the_container_reaches() {
        let (d, s) = database().await;
        let host = server_address(
            "dev",
            &s.node,
            s.address.as_deref(),
            s.bridge_address.as_deref(),
        )
        .unwrap();
        // On the server's own node the container goes over the bridge, never to its own loopback.
        assert_eq!(host.to_string(), "10.253.0.1");
        let v = database_values("REPORTING", &d, &s, host);
        assert_eq!(
            Value::Object(v.clone()),
            json!({"REPORTING_CONNECTION": "pgsql", "REPORTING_HOST": "10.253.0.1", "REPORTING_PORT": "5433",
                   "REPORTING_DATABASE": "shop_dev", "REPORTING_USERNAME": "shop_dev", "REPORTING_PASSWORD": "pw"})
        );
        assert_eq!(
            v.keys().cloned().collect::<std::collections::BTreeSet<_>>(),
            database_keys("REPORTING").into_iter().collect()
        );
        // From another node, the server node's private address.
        let far = server_address(
            "far",
            &s.node,
            s.address.as_deref(),
            s.bridge_address.as_deref(),
        );
        assert_eq!(far.unwrap().to_string(), "10.0.0.7");
        assert!(server_address("far", &s.node, None, Some("10.253.0.1")).is_none());
    }

    #[test]
    fn access_holds_every_attached_server_and_the_reverb_listener() {
        let env: Map<String, Value> = serde_json::from_value(json!({
            "DB_HOST": "10.253.0.1", "DB_PORT": "5432",
            "REPORTING_HOST": "10.0.0.9", "REPORTING_PORT": "5433",
            "LEFT_HOST": "10.0.0.5", "LEFT_PORT": "5432",
        }))
        .unwrap();
        let records = vec![
            wdb::NodeRecord {
                node: "a-ws".into(),
                epoch: "e".into(),
                revision: 3,
                address: "10.0.0.8".into(),
                bridge_address: None,
                applied_at: Utc::now(),
            },
            wdb::NodeRecord {
                node: "dev".into(),
                epoch: "e".into(),
                revision: 3,
                address: "10.0.0.7".into(),
                bridge_address: Some("10.253.0.1".into()),
                applied_at: Utc::now(),
            },
        ];
        // The Instance's own node serves Reverb, so it is the listener.
        let listener = listener_for("dev", &records);
        assert_eq!(listener.unwrap().node, "dev");
        let a = access(
            "dev",
            &["DB".into(), "REPORTING".into()],
            &env,
            listener,
            "alt",
            &[],
        );
        assert_eq!(
            a["endpoints"],
            json!([{"address": "10.0.0.9", "port": 5433}, {"address": "10.253.0.1", "port": 5432},
                   {"address": "10.253.0.1", "port": 8443}])
        );
        assert_eq!(
            a["hosts"],
            json!([{"address": "10.253.0.1", "name": "reverb.alt"}])
        );
        // Elsewhere the first websocket node by name, at its private address; with nothing attached, nothing.
        assert_eq!(listener_for("far", &records).unwrap().node, "a-ws");
        let none = access("far", &[], &env, None, "alt", &[]);
        assert_eq!(none, json!({"endpoints": [], "hosts": []}));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn reverb_keys_point_at_the_private_listener() {
        let app = App {
            id: 1,
            name: "shop".into(),
            reserved: false,
            app_id: "id".into(),
            key: "key".into(),
            secret: crate::db::encrypt("sec".to_owned()).await.unwrap(),
            credential_generation: 1,
            created_at: Utc::now(),
            revision: 2,
        };
        let v = reverb_values(&app, "alt");
        assert_eq!(v.keys().count(), REVERB_KEYS.len());
        assert_eq!(v["REVERB_HOST"], "reverb.alt");
        assert_eq!(v["REVERB_PORT"], "8443");
        assert_eq!(v["REVERB_SCHEME"], "https");
        assert_eq!(v["BROADCAST_CONNECTION"], "reverb");
    }

    #[test]
    fn only_a_stored_key_with_another_value_conflicts() {
        let stored: Map<String, Value> = serde_json::from_value(
            json!({"DB_HOST": "10.0.0.1", "DB_PORT": "5433", "APP_KEY": "k"}),
        )
        .unwrap();
        let values: Map<String, Value> = serde_json::from_value(
            json!({"DB_HOST": "127.0.0.1", "DB_PORT": "5433", "DB_DATABASE": "x"}),
        )
        .unwrap();
        assert_eq!(conflicts(&stored, &values), ["DB_HOST"]);
        assert!(!super::stored(&stored, &values));
    }

    #[test]
    fn params_carry_values_to_write_and_fingerprints_to_remove() {
        let stored: Map<String, Value> =
            serde_json::from_value(json!({"DB_PASSWORD": "old pw", "DB_HOST": "127.0.0.1"}))
                .unwrap();
        let mut change = Change {
            instance_id: 3,
            node: "dev".into(),
            production: false,
            application: "/srv/workspace".into(),
            set: serde_json::from_value(json!({"REVERB_HOST": "reverb.orbit"})).unwrap(),
            forget: vec!["DB_PASSWORD".into(), "DB_HOST".into(), "DB_PORT".into()],
            access: json!({"endpoints": []}),
            restore_autostart: false,
        };
        let p = change.params(&stored);
        assert_eq!(p["access"], json!({"endpoints": []}));
        // A development container is the node's default target; a production Instance names its flavor.
        assert!(p.get("flavor").is_none());
        change.production = true;
        assert_eq!(change.params(&stored)["flavor"], "production");
        assert_eq!(
            p["environment"]["set"],
            json!([{"key": "REVERB_HOST", "value": "reverb.orbit"}])
        );
        let remove = p["environment"]["remove"].as_array().unwrap();
        // Only stored keys can be found in the file; the quoted value is what the node wrote.
        assert_eq!(remove.len(), 2);
        assert_eq!(remove[0]["key"], "DB_PASSWORD");
        assert_eq!(
            remove[0]["fingerprint"],
            fingerprint("DB_PASSWORD", "\"old pw\"")
        );
        assert!(!p.to_string().contains("old pw"));
        // The agent's test computes the same digest for `A=1`.
        assert_eq!(
            fingerprint("A", "1"),
            "f1d316d330440dea46d96ad43f6562ff9411c1b84700794dcd584f18146a18f6"
        );
    }
}
