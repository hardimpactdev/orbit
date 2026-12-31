//! What an Instance attaches: databases under a key prefix and one websocket app (`instance:database:add`,
//! `instance:database:remove`, `instance:websocket:add`, `instance:websocket:remove`).
//!
//! The keys follow Orbit's `DatabaseConnectionEnvProjection` and `WebSocketAppEnvProjection`; the stored values are the
//! Instance's `environment`, as Orbit's `InstanceEnvironmentStore`. Orbit stores and leaves the file to `env:sync`; slice
//! 2 writes `.env` at once, so each change is a short Operation: the node runs `instance.connection_environment` (the
//! container's access to its servers, the keys in `.env`, the units restarted), then the Hub records the attachment
//! and the stored keys. A failed run records no attachment, so the same call can run again.
//!
//! The container's access is the whole set after the change ([`access`]): one ACL rule per attached server (its address
//! and port), and for the websocket app the hosts line `reverb.<suffix>` and the authority that signed Reverb's listener.
//! A server on the Instance's own node is reached at the Instance bridge's address, one on another node at that node's
//! private address (Orbit reaches its servers over WireGuard). The stored values are those of the Instance's own node. The
//! worker of a split Instance is on another one, where a server on the Instance's node answers at its private address
//! ([`WorkerView`]).
//!
//! A server or listener on a node with strict access admits a consumer only once its firewall says so. The way opens with
//! `firewall::paths`, for which [`endpoint_nodes`] and [`listener_node`] name the node behind each endpoint. A change opens what
//! is new to its Instance before either side gets an order ([`Change::open_paths`]). An environment that a failed change may have
//! written stays on record with its values (`db::held_paths`): its paths stay open, every other change leaves the container's access
//! to it ([`Order::keep_unfinished`]), and the next change of the same keys finds the lines to take out.
//!
//! A production Instance's change lands in its live release container; with no release yet the node defers it, and the
//! first release takes the stored keys and the same access from its plan ([`current_access`]).

use crate::locks::{Claim, Key, ResourceKind};
use std::collections::BTreeSet;
use std::future::Future;
use std::net::Ipv4Addr;

use chrono::Utc;
use orbit_proto::action;
use orbit_proto::production::ReleaseRole;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{JobResult, db_err, require_online};
use crate::firewall::exposures::{EndpointNode, Opening};
use crate::{
    AppState,
    db::{
        databases::{self as ddb, Database, Server},
        held_paths::{self, Attached, Carried, Unfinished, Written},
        instances::{self as idb, Instance},
        node_services as nsdb,
        websockets::{self as wdb, App},
    },
    firewall::{
        exposures::Records,
        paths::{self, Admission, Ways},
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

/// The one of [`REVERB_KEYS`] that no database attachment can write.
pub const REVERB_APP: &str = "REVERB_APP_ID";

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

    /// The endpoint of `node` as the worker reaches it.
    fn node(&self, mut node: EndpointNode) -> EndpointNode {
        if let Some(there) = self.host(&node.address, node.port.into()) {
            node.address = there.to_owned();
        }
        node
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

/// `stored` with the values that a change writes.
fn set_over(stored: &Map<String, Value>, set: &Map<String, Value>) -> Map<String, Value> {
    let mut env = stored.clone();
    env.extend(set.clone());
    env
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
    /// Keys that an unfinished change wrote over ([`held_paths::unfinished`]). Each gets its stored value back, unless somebody
    /// changed its line since.
    pub restore: Vec<String>,
    /// The node behind each endpoint that this change adds, as the web side reaches it. Those of the attachments on record are
    /// known ([`endpoint_nodes`]).
    pub adds: Vec<EndpointNode>,
    /// What this change attaches. When it fails after it may have written the environment, a detach of the same one takes it out.
    pub attaches: Option<Attached>,
}

/// The nodes behind the endpoints that the Instance's databases and services on record give its containers on `consumer`
/// ([`current_access_for_node`]).
pub async fn endpoint_nodes(i: &Instance, consumer: &str) -> crate::db::Result<Vec<EndpointNode>> {
    let env = environment_on(i, consumer).await?;
    let mut nodes = database_nodes(&ddb::targets(i.id).await?, &env).await?;
    let services = nsdb::list(i.id).await?;
    nodes.extend(services.iter().map(service_node));
    Ok(nodes)
}

/// The node of each database in `targets`, where a container with `env` dials it.
async fn database_nodes(
    targets: &[ddb::Target],
    env: &Map<String, Value>,
) -> crate::db::Result<Vec<EndpointNode>> {
    let mut nodes = Vec::new();
    for target in targets {
        let server = ddb::get_server_by_id(target.database.server_id).await?;
        let dialed = database_endpoint(env, &target.prefix);
        nodes.extend(
            server
                .zip(dialed)
                .map(|(server, at)| server_nodes(&server, at)),
        );
    }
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
    let binding = listener_in(node, access).await?;
    wdb::doubt(instance_id, side, &binding).await.map(drop)
}

/// Whether the node's `answer` says that no release serves there, so nothing took the change.
fn is_deferred(answer: &Value) -> bool {
    answer["environment"]["status"] == "deferred"
}

/// [`bind_listener`], for a node's `answer` to an order that carried `access`. A production Instance without a release has no
/// container yet, and so no listener. But when an earlier order left the side unresolved, one that nothing took settles nothing: only
/// a detach does.
async fn bind_answered(
    instance_id: i64,
    side: wdb::Side,
    node: &str,
    access: &Value,
    answer: &Value,
) -> crate::db::Result<()> {
    if is_deferred(answer) {
        if reverb_address(access).is_some() && wdb::is_unresolved(instance_id, side).await? {
            return Ok(());
        }
        return wdb::bind(instance_id, side, &wdb::Binding::None).await;
    }
    bind_listener(instance_id, side, node, access).await
}

/// Sends `instance.connection_environment` with `access` as the step `step`, for the container of `side` on `node`, and records
/// the listener it has then.
async fn send_access(
    state: &AppState,
    side: (i64, wdb::Side),
    node: &str,
    access: &Value,
    step: &str,
    params: Value,
) -> JobResult {
    let sent = write_environment(state, side, node, access, step, params).await;
    sent.map_err(|(error, _)| error)
}

/// [`send_access`]. A failure says whether the node left the environment as it was: it never started, or its receipt says that it
/// wrote nothing. Any other one can come after the file changed. That says nothing about the listener: the container may have
/// taken the access all the same.
async fn write_environment(
    state: &AppState,
    (instance_id, side): (i64, wdb::Side),
    node: &str,
    access: &Value,
    step: &str,
    params: Value,
) -> Result<Value, (super::JobError, bool)> {
    let unknown = |error: laravel::Error| (db_err(error).into(), false);
    doubt_listener(instance_id, side, node, access)
        .await
        .map_err(unknown)?;
    let Some(answer) = deliver(state, node, step, params).await? else {
        wdb::keep(instance_id, side).await.map_err(unknown)?;
        return Err((orbit_proto::rpc::cancelled(), true));
    };
    if is_deferred(&answer) {
        wdb::keep(instance_id, side).await.map_err(unknown)?;
    }
    bind_answered(instance_id, side, node, access, &answer)
        .await
        .map_err(unknown)?;
    Ok(answer)
}

/// Sends the order `step` alone. None when the node says that it never started. A failure is that of [`write_environment`].
async fn deliver(
    state: &AppState,
    node: &str,
    step: &str,
    params: Value,
) -> Result<Option<Value>, (super::JobError, bool)> {
    let kind = action::INSTANCE_CONNECTION_ENVIRONMENT;
    let id = super::step_order_id(kind, step);
    let sent = super::send_order_receipt_outcome(state, node, kind, params, id).await;
    match sent.map_err(|error| (error, false))? {
        super::OrderReceiptOutcome::Receipt(receipt) => {
            let unwritten = receipt.output[orbit_proto::instance::ENVIRONMENT_WRITTEN] == false;
            let answer = receipt.into_result().map_err(|error| (error, unwritten))?;
            Ok(Some(answer))
        }
        super::OrderReceiptOutcome::FencedPreStart => Ok(None),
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
    let params = change.access_params(&change.access, Some(ReleaseRole::Worker));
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
        restore: Vec::new(),
        adds: Vec::new(),
        attaches: None,
    })
}

/// What the web side of an Instance has now: its access but for the websocket listener, the node behind each endpoint, and the node of
/// the listener that it was given last for certain. That is not always the one it would get today.
pub struct WebSide {
    pub access: Value,
    pub nodes: Vec<EndpointNode>,
    pub listener: Option<String>,
}

pub async fn web_side(i: &Instance, suffix: &str) -> crate::db::Result<WebSide> {
    let targets = ddb::targets(i.id).await?.into_iter();
    let prefixes: Vec<String> = targets.map(|target| target.prefix).collect();
    let services = nsdb::list(i.id).await?;
    Ok(WebSide {
        access: access(&i.node, &prefixes, &i.environment, None, suffix, &services),
        nodes: endpoint_nodes(i, &i.node).await?,
        listener: wdb::last_listener(i.id, wdb::Side::Web).await?,
    })
}

/// What unfinished changes leave in the `.env` of an Instance whose container moves with its file.
#[derive(Default)]
pub struct Leftovers {
    pub carried: Vec<Carried>,
    /// Every way that they need from the new node, those that nobody could come through too.
    pub openings: Vec<Opening>,
    /// The stored keys that go as they are in the file: together with the others of an unfinished attachment they name its service.
    pub kept: BTreeSet<String>,
    /// The lines that lead nowhere from the new node, with the value they get there, and the fingerprint of each as it was: a line
    /// that somebody changed since stays.
    pub set: Vec<Value>,
    pub remove: Vec<Value>,
}

/// The keys of the host and the port that `values` have an app dial together.
fn endpoint_keys(values: &Map<String, Value>) -> Option<[String; 2]> {
    values.keys().find_map(|host| {
        let port = format!("{}_PORT", host.strip_suffix("_HOST")?);
        values.contains_key(&port).then(|| [host.clone(), port])
    })
}

/// Which of the stored keys in `env` go as they are when a file moves that can hold what is `left` ([`Leftovers::kept`]). The host and
/// the port of an attachment are one endpoint. When the stored values put another one in its place, every stored key is written again
/// and nothing leads to the service any more. Otherwise all its keys stay together: half an endpoint beside a stored half would name
/// a service that nobody attached. The keys in `live`, of what is attached, are always written.
fn kept_keys(
    env: &Map<String, Value>,
    left: &[Unfinished],
    live: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut kept = BTreeSet::new();
    for web in left.iter().flat_map(|unfinished| &unfinished.written) {
        let Some(endpoint) = endpoint_keys(&web.values) else {
            continue;
        };
        let line = |value: &Value| super::instances::render_value(value);
        let same = |key: &String| env.get(key).map(line) == web.values.get(key).map(line);
        let replaced =
            endpoint.iter().all(|key| env.contains_key(key)) && !endpoint.iter().all(same);
        if !replaced && !endpoint.iter().any(|key| live.contains(key)) {
            kept.extend(
                web.values
                    .keys()
                    .filter(|key| !live.contains(*key))
                    .cloned(),
            );
        }
    }
    kept
}

/// Where a container of `i` reaches database `server` from the node `to`, when `host` and `port` in its file lead there now. What is on
/// the Instance's own node it reaches over the bridge, and from `to` at the private address. None when the server has left that address:
/// whoever is there now is not the one that was attached.
async fn moved_host(
    i: &Instance,
    to: &str,
    server: &Server,
    (host, port): (Ipv4Addr, u16),
) -> Result<Option<Ipv4Addr>, super::JobError> {
    let is = |address: &Option<String>| address.as_deref() == Some(host.to_string().as_str());
    if server.port != i64::from(port) {
        return Ok(None);
    }
    if is(&server.address) {
        return Ok(Some(host));
    }
    if is(&server.lan_address) {
        let there = database_address(to, server, ddb::Network::Lan).await;
        return match there.map_err(db_err)? {
            Some(there) => Ok(Some(there)),
            None => Err(super::JobError::coded(
                "database.network_unavailable",
                format_args!(
                    "node {to} does not reach database server {} over the LAN, which an attachment that failed may have left in the Instance: attach it again or detach it",
                    server.slug
                ),
            )),
        };
    }
    let local = server.node == i.node && is(&server.bridge_address);
    let address = server.address.as_deref().filter(|_| local);
    Ok(address.and_then(|address| address.parse().ok()))
}

/// Takes along what unfinished changes may have left in the `.env` of development Instance `i`, which moves to the node `to` and gets
/// the keys of `env` written there, but for [`Leftovers::kept`]. Answers `access`, that of its attachments there, with the services that
/// the rest leads to, and that rest. Reverb is reached at the listener that `to` picks, where every app is served.
pub async fn take_along(
    state: &AppState,
    i: &Instance,
    to: &str,
    env: &Map<String, Value>,
    mut access: Value,
) -> Result<(Value, Leftovers), super::JobError> {
    let mut out = Leftovers::default();
    let mut left = held_paths::unfinished(i.id).await.map_err(db_err)?;
    if left.is_empty() {
        return Ok((access, out));
    }
    for unfinished in &mut left {
        unfinished.written.retain(|w| w.side == wdb::Side::Web);
    }
    let targets = ddb::targets(i.id).await.map_err(db_err)?;
    let mut live: BTreeSet<String> = targets
        .iter()
        .flat_map(|target| database_keys(&target.prefix))
        .collect();
    if wdb::target(i.id).await.map_err(db_err)?.is_some() {
        live.extend(REVERB_KEYS.map(str::to_owned));
    }
    out.kept = kept_keys(env, &left, &live);
    let active = wdb::node_records().await.map_err(db_err)?;
    let records = Records::load(state, None).await?;
    for mut unfinished in left {
        let mut openings = Vec::new();
        for web in &mut unfinished.written {
            web.values
                .retain(|key, _| !env.contains_key(key) || out.kept.contains(key));
            web.listener = None;
            let endpoint = endpoint_keys(&web.values).filter(|[host, _]| out.kept.contains(host));
            let Some([host_key, _]) = endpoint else {
                continue;
            };
            let known = match unfinished.attached {
                Some(Attached::Database(id)) => {
                    let server = ddb::server_of(id).await.map_err(db_err)?;
                    let prefix = host_key.strip_suffix("_HOST");
                    let dialed = prefix.and_then(|p| database_endpoint(&web.values, p));
                    let Some((server, (host, port))) = server.zip(dialed) else {
                        continue;
                    };
                    let Some(there) = moved_host(i, to, &server, (host, port)).await? else {
                        continue;
                    };
                    if there != host {
                        let line = fingerprint(&host_key, &host.to_string());
                        let there = there.to_string();
                        out.set.push(json!({"key": host_key, "value": there}));
                        out.remove
                            .push(json!({"key": host_key, "fingerprint": line}));
                        web.values.insert(host_key, there.into());
                    }
                    server_nodes(&server, (there, port))
                }
                Some(Attached::WebsocketApp(_)) => {
                    let picked = listener_for(to, &active);
                    let Some((picked, at)) = picked.zip(listener_at(to, picked)) else {
                        continue;
                    };
                    access = with_listener(access, &state.domain_suffix, Some(at.clone()));
                    web.listener = Some(at.clone());
                    EndpointNode {
                        node: picked.node.clone(),
                        address: at,
                        port: REVERB_PORT,
                    }
                }
                // A rewrite of what is attached: that is on record.
                None => continue,
            };
            let endpoint = json!({"address": known.address, "port": known.port});
            let own = json!({"endpoints": [endpoint]});
            openings.extend(records.endpoints(to, &own, &[known]));
            if let Some(endpoints) = access["endpoints"].as_array_mut() {
                endpoints.push(endpoint);
                endpoints.sort_by_key(Value::to_string);
                endpoints.dedup();
            }
        }
        unfinished.written.retain(|web| !web.values.is_empty());
        if unfinished.written.is_empty() {
            continue;
        }
        out.carried.push(Carried {
            openings: paths::used(&records, &openings),
            unfinished,
        });
        out.openings.extend(openings);
    }
    // Two tries of one attachment leave the same line.
    for lines in [&mut out.set, &mut out.remove] {
        lines.sort_by_key(Value::to_string);
        lines.dedup();
    }
    Ok((access, out))
}

/// What one side of an Instance gets from a change, and the order that takes it there.
struct Order {
    side: wdb::Side,
    node: String,
    step: String,
    role: Option<ReleaseRole>,
    access: Value,
    /// The values to write, and those on record, as this side has them.
    set: Map<String, Value>,
    stored: Map<String, Value>,
    /// [`Change::adds`], as this side reaches them.
    adds: Vec<EndpointNode>,
}

impl Order {
    /// Where the values to write have the app dial a database.
    fn written(&self) -> Vec<(Ipv4Addr, u16)> {
        dialed(&self.stored, &self.set)
    }

    /// Leaves this side of the Instance the access that an unfinished change may have given its app, as far as this change does not
    /// settle it. The node replaces the whole access with every order. Reverb's name leads to one address only, and every app is
    /// served there: the listener that the side has for certain, or else the one that the unfinished change gave it.
    async fn keep_unfinished(
        &mut self,
        instance_id: i64,
        suffix: &str,
        left: &[Unfinished],
        settled: &BTreeSet<&str>,
    ) -> crate::db::Result<()> {
        let access = left_access(self.access.take(), self.side, &self.stored, left, settled);
        let written = left.iter().flat_map(|unfinished| &unfinished.written);
        let listener = written
            .filter(|written| written.side == self.side && written.values.contains_key(REVERB_APP))
            .filter_map(|written| written.listener.clone())
            .next_back()
            .filter(|_| !settled.contains(REVERB_APP));
        self.access = access;
        let Some(listener) = listener else {
            return Ok(());
        };
        let certain = match wdb::settled_listener(instance_id, self.side).await? {
            Some(node) => wdb::node_record(&node).await?,
            None => None,
        };
        let at = listener_at(&self.node, certain.as_ref()).unwrap_or(listener);
        self.access = with_listener(self.access.take(), suffix, Some(at));
        Ok(())
    }
}

/// Where the values of `set`, over those `stored`, have an app dial a database.
fn dialed(stored: &Map<String, Value>, set: &Map<String, Value>) -> Vec<(Ipv4Addr, u16)> {
    let env = set_over(stored, set);
    let prefix = |key: &String| {
        let prefix = key.strip_suffix("_HOST").or(key.strip_suffix("_PORT"))?;
        Some(prefix.to_owned())
    };
    let prefixes: BTreeSet<_> = set.keys().filter_map(prefix).collect();
    prefixes
        .iter()
        .filter_map(|prefix| database_endpoint(&env, prefix))
        .collect()
}

/// `access` of `side` with the databases that the unfinished changes in `left` may have given it, but for those of the keys in
/// `settled`.
fn left_access(
    mut access: Value,
    side: wdb::Side,
    stored: &Map<String, Value>,
    left: &[Unfinished],
    settled: &BTreeSet<&str>,
) -> Value {
    let written = left.iter().flat_map(|unfinished| &unfinished.written);
    for written in written.filter(|written| written.side == side) {
        let mut values = written.values.clone();
        values.retain(|key, _| !settled.contains(key.as_str()));
        if let Some(endpoints) = access["endpoints"].as_array_mut() {
            let dialed = dialed(stored, &values).into_iter();
            endpoints.extend(
                dialed.map(|(host, port)| json!({"address": host.to_string(), "port": port})),
            );
            endpoints.sort_by_key(Value::to_string);
            endpoints.dedup();
        }
    }
    access
}

impl Change {
    /// The params of a change that only sets the access.
    fn access_params(&self, access: &Value, role: Option<ReleaseRole>) -> Value {
        self.params(&Map::new(), &Map::new(), &[], access, role)
    }

    /// The node's params, with the values to write and those on `stored` record as the side has them. Values to remove travel as
    /// fingerprints only: those stored, and those that an unfinished change may have `left` in the file.
    fn params(
        &self,
        set: &Map<String, Value>,
        stored: &Map<String, Value>,
        left: &[Map<String, Value>],
        access: &Value,
        role: Option<ReleaseRole>,
    ) -> Value {
        let line =
            |key: &str, value: &Value| fingerprint(key, &super::instances::render_value(value));
        let lines = |key: &str, envs: &mut dyn Iterator<Item = &Map<String, Value>>| {
            let lines: BTreeSet<String> = envs
                .filter_map(|env| env.get(key))
                .map(|value| line(key, value))
                .collect();
            lines
        };
        let mut set: Vec<Value> = set
            .iter()
            .map(|(k, v)| json!({"key": k, "value": super::instances::render_value(v)}))
            .collect();
        let mut remove = Vec::new();
        let mut take_out = |key: &str, lines: BTreeSet<String>| {
            let lines = lines.iter();
            remove.extend(lines.map(|line| json!({"key": key, "fingerprint": line})));
        };
        for key in &self.forget {
            take_out(key, lines(key, &mut std::iter::once(stored).chain(left)));
        }
        // A key both set and removed gets the value only in place of a line named here. An agent from before that refuses it.
        for key in &self.restore {
            let lines = lines(key, &mut left.iter());
            if let Some(former) = stored.get(key).filter(|_| !lines.is_empty()) {
                set.push(json!({"key": key, "value": super::instances::render_value(former)}));
                take_out(key, lines);
            }
        }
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

    /// Whether this change is about the websocket app. Any other one leaves each side the listener it has.
    fn is_about_websocket(&self) -> bool {
        self.set.contains_key(REVERB_APP) || self.forget.iter().any(|key| key == REVERB_APP)
    }

    /// The keys that nothing unfinished is left of once this change succeeded.
    fn settles(&self) -> BTreeSet<&str> {
        let keys = self.set.keys().chain(&self.forget).chain(&self.restore);
        keys.map(String::as_str).collect()
    }

    /// The orders for the sides of `i`, the web side first, named after `step`.
    async fn orders(
        &self,
        state: &AppState,
        i: &Instance,
        step: &str,
    ) -> Result<Vec<Order>, super::JobError> {
        let suffix = &state.domain_suffix;
        let kept = !self.is_about_websocket() && wdb::target(i.id).await.map_err(db_err)?.is_some();
        let mut web = Order {
            side: wdb::Side::Web,
            node: self.node.clone(),
            step: step.to_owned(),
            role: None,
            access: self.access.clone(),
            set: self.set.clone(),
            stored: i.environment.clone(),
            adds: self.adds.clone(),
        };
        if kept {
            let listener = kept_listener(i.id, web.side, &web.node).await?;
            let at = listener_at(&web.node, listener.as_ref());
            web.access = with_listener(web.access, suffix, at);
        }
        let Some(worker_node) = i.worker_node.as_deref() else {
            return Ok(vec![web]);
        };
        web.step = format!("{step}-web");
        web.role = Some(ReleaseRole::Web);
        let view = WorkerView::load(&self.node, worker_node)
            .await
            .map_err(db_err)?;
        let targets = ddb::targets(i.id).await.map_err(db_err)?;
        let side = wdb::Side::Worker;
        let listener = if kept {
            kept_listener(i.id, side, worker_node).await?
        } else {
            let active = wdb::node_records().await.map_err(db_err)?;
            listener_for(worker_node, &active).cloned()
        };
        let mut access = view.access(self.access.clone());
        if kept || reverb_address(&access).is_some() {
            let at = listener_at(worker_node, listener.as_ref());
            access = with_listener(access, suffix, at);
        }
        let after = set_over(&i.environment, &self.set);
        let written = self.set.keys().filter_map(|key| key.strip_suffix("_HOST"));
        let mut set = view.environment(&after, written);
        set.retain(|key, _| self.set.contains_key(key));
        let worker = Order {
            side,
            node: worker_node.to_owned(),
            step: format!("{step}-worker"),
            role: Some(ReleaseRole::Worker),
            access,
            set,
            stored: view.environment(&i.environment, targets.iter().map(|t| t.prefix.as_str())),
            adds: self
                .adds
                .iter()
                .cloned()
                .map(|add| view.node(add))
                .collect(),
        };
        Ok(vec![web, worker])
    }

    /// Opens the way from the node of each of `orders` to every endpoint that this change writes or adds, or that is new to the
    /// Instance, also when another Instance has it on record. What the Instance had already is in use and needs nothing, so a
    /// change that only takes something out opens nothing. Answers the paths that it uses, and the admission to them, which its caller
    /// keeps until the last order is answered. An Operation that did so as `step` before a Hub restart asks nobody again, unless a switch
    /// to strict access came since.
    async fn open_paths(
        &self,
        state: &AppState,
        i: &Instance,
        orders: &[Order],
        step: &str,
    ) -> Result<(Vec<Opening>, Option<Admission>), super::JobError> {
        if self.set.is_empty() && self.adds.is_empty() {
            return Ok((Vec::new(), None));
        }
        let used = std::sync::Mutex::new(Vec::new());
        let using = &used;
        let plan = move || async move {
            let records = Records::load(state, None).await?;
            let opened = self.openings(state, i, orders, &records).await?;
            *using.lock().expect("used paths") = paths::used(&records, &opened);
            Ok((records, Ways::opened(opened)))
        };
        let what: Vec<_> = orders
            .iter()
            .map(|order| (&order.node, &order.access["endpoints"]))
            .collect();
        let step = format!("{step}-paths");
        let admission = paths::open_once(state, &step, json!(what), plan).await?;
        Ok((used.into_inner().expect("used paths"), Some(admission)))
    }

    /// What [`Self::open_paths`] opens, by `records`.
    async fn openings(
        &self,
        state: &AppState,
        i: &Instance,
        orders: &[Order],
        records: &Records,
    ) -> Result<Vec<Opening>, super::JobError> {
        let mut openings = Vec::new();
        for order in orders {
            let consumer = order.node.as_str();
            let before = current_access_for_node(i, consumer, &state.domain_suffix)
                .await
                .map_err(db_err)?;
            let before = before["endpoints"].as_array();
            let on_record = endpoint_nodes(i, consumer).await.map_err(db_err)?;
            let listener = listener_node(consumer, &order.access)
                .await
                .map_err(db_err)?;
            let written = order.written();
            for endpoint in order.access["endpoints"].as_array().into_iter().flatten() {
                let is_at = |node: &&EndpointNode| {
                    endpoint["address"] == *node.address && endpoint["port"] == node.port
                };
                let mut known: Vec<_> = order.adds.iter().filter(is_at).cloned().collect();
                let is_listener = endpoint["port"] == REVERB_PORT
                    && endpoint["address"].as_str() == reverb_address(&order.access);
                if is_listener && self.is_about_websocket() {
                    known.extend(listener.clone());
                }
                let is_written = written.iter().any(|(host, port)| {
                    endpoint["address"] == host.to_string() && endpoint["port"] == *port
                });
                let had = match is_listener {
                    true => !self.is_about_websocket(),
                    false => before.is_some_and(|before| before.contains(endpoint)),
                };
                if known.is_empty() && !is_written && had {
                    continue;
                }
                // What the change names there counts alone: an attachment on record can have the same address on another LAN.
                if known.is_empty() {
                    known.extend(on_record.iter().filter(is_at).cloned());
                }
                let access = json!({"endpoints": [endpoint]});
                openings.extend(records.endpoints(consumer, &access, &known));
            }
        }
        Ok(openings)
    }

    /// Records, as `step`, what `orders` may leave in the environment before the first of them is sent, with the `openings` it
    /// needs. None for a change that writes no value.
    async fn begin(
        &self,
        orders: &[Order],
        openings: &[Opening],
        step: &str,
    ) -> Result<Option<i64>, super::JobError> {
        let Some(operation) = super::running_operation().filter(|_| !self.set.is_empty()) else {
            return Ok(None);
        };
        let about = self.is_about_websocket();
        let listener = |order: &Order| {
            reverb_address(&order.access)
                .filter(|_| about)
                .map(str::to_owned)
        };
        let written = orders.iter().map(|order| Written {
            side: order.side,
            values: order.set.clone(),
            listener: listener(order),
        });
        let written: Vec<_> = written.collect();
        let begun = crate::db::transaction(async |_| {
            let (instance, attached) = (self.instance_id, self.attaches);
            let id = held_paths::begin(operation, instance, attached, &written, openings).await?;
            super::record_step(step, &json!(id))
                .await
                .map_err(laravel::Error::msg)?;
            Ok(id)
        });
        Ok(Some(begun.await.map_err(db_err)?))
    }
}

/// The listener that the container of `side` on `node` keeps through a change that is not about the websocket app: the one it was
/// given last for certain, whatever became of that listener's role. One that never got any takes the one it would pick.
async fn kept_listener(
    instance_id: i64,
    side: wdb::Side,
    node: &str,
) -> Result<Option<wdb::NodeRecord>, super::JobError> {
    if let Some(last) = wdb::last_listener(instance_id, side)
        .await
        .map_err(db_err)?
        && let Some(record) = wdb::node_record(&last).await.map_err(db_err)?
    {
        return Ok(Some(record));
    }
    let active = wdb::node_records().await.map_err(db_err)?;
    Ok(listener_for(node, &active).cloned())
}

/// Where a container on `node` reaches `listener`.
fn listener_at(node: &str, listener: Option<&wdb::NodeRecord>) -> Option<String> {
    let l = listener?;
    let bridge = l.bridge_address.as_deref();
    let at = server_address(node, &l.node, Some(&l.address), bridge)?;
    Some(at.to_string())
}

/// `access` with Reverb's name at the address `at`, in place of any other. Without one it stays as it is.
fn with_listener(mut access: Value, suffix: &str, at: Option<String>) -> Value {
    let Some(at) = at else {
        return access;
    };
    let former = reverb_address(&access).map(str::to_owned);
    if former.as_ref() == Some(&at) {
        return access;
    }
    let list = |value: &mut Value| match value.take() {
        Value::Array(list) => list,
        _ => Vec::new(),
    };
    let mut endpoints = list(&mut access["endpoints"]);
    endpoints.retain(|e| e["port"] != REVERB_PORT || e["address"].as_str() != former.as_deref());
    endpoints.push(json!({"address": at, "port": REVERB_PORT}));
    let mut hosts = list(&mut access["hosts"]);
    let name = format!("reverb.{suffix}");
    hosts.retain(|h| h["name"] != *name);
    hosts.push(json!({"address": at, "name": name}));
    for list in [&mut endpoints, &mut hosts] {
        list.sort_by_key(Value::to_string);
        list.dedup();
    }
    access["endpoints"] = endpoints.into();
    access["hosts"] = hosts.into();
    access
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

/// The change that has each side of `i` take the one of `listeners` that it picks, and its orders, named after `step`. The app
/// credentials stay as they are.
async fn rebind(
    state: &AppState,
    i: &Instance,
    listeners: &[wdb::NodeRecord],
    step: &str,
) -> Result<(Change, Vec<Order>), super::JobError> {
    let targets = ddb::targets(i.id).await.map_err(db_err)?;
    let prefixes: Vec<_> = targets.into_iter().map(|target| target.prefix).collect();
    let services = nsdb::list(i.id).await.map_err(db_err)?;
    let suffix = &state.domain_suffix;
    let mut sides = vec![(wdb::Side::Web, &i.node, step.to_owned(), None)];
    if let Some(worker_node) = &i.worker_node {
        let (web, worker) = (ReleaseRole::Web, ReleaseRole::Worker);
        sides = vec![
            (wdb::Side::Web, &i.node, format!("{step}-web"), Some(web)),
            (
                wdb::Side::Worker,
                worker_node,
                format!("{step}-worker"),
                Some(worker),
            ),
        ];
    }
    let mut orders = Vec::new();
    for (side, node, step, role) in sides {
        let stored = environment_on(i, node).await.map_err(db_err)?;
        let listener = listener_for(node, listeners);
        let added = listener
            .zip(listener_at(node, listener))
            .map(|(l, address)| EndpointNode {
                node: l.node.clone(),
                address,
                port: REVERB_PORT,
            });
        orders.push(Order {
            side,
            node: node.clone(),
            step,
            role,
            access: access(node, &prefixes, &stored, listener, suffix, &services),
            set: Map::new(),
            stored,
            adds: added.into_iter().collect(),
        });
    }
    let mut change = access_only(i, orders[0].access.clone()).await?;
    change.adds = orders.iter().flat_map(|o| o.adds.clone()).collect();
    Ok((change, orders))
}

/// Opens, before the first rebind of a move, the way of each side of `i` to the one of `listeners` that it picks, and keeps the
/// way to the listener that it has. Both end with the running Operation.
///
/// # Errors
///
/// As [`paths::open`]: `firewall.path_not_open` when a side would not get in at its next listener.
pub async fn open_rebind(
    state: &AppState,
    i: &Instance,
    listeners: &[wdb::NodeRecord],
) -> Result<(), super::JobError> {
    let (change, orders) = rebind(state, i, listeners, "").await?;
    let records = Records::load(state, None).await?;
    let mut former = Vec::new();
    for order in &orders {
        let ways = former_ways(&records, i.id, order).await;
        former.extend(ways.map_err(db_err)?);
    }
    paths::keep(state, former).await?;
    // The rebind itself opens them again: a move does so for all of them before the first one.
    let step = format!("open-{}", i.id);
    let opened = change.open_paths(state, i, &orders, &step).await;
    opened.map(drop)
}

/// Has the record of what `change` adds wait for a switch of a node on the way to strict access, while nothing of the Instance runs: the
/// record alone opens the ways of its sides there, and its first deploy uses them. The caller keeps the answer until that is written.
///
/// # Errors
///
/// As [`paths::open`], when it had to wait and the node does not let a side through then. The first deploy finds out about any other node.
pub async fn before_record(
    state: &AppState,
    change: &Change,
) -> Result<Admission, super::JobError> {
    let i = idb::get(change.instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {} was removed", change.instance_id))?;
    let orders = change.orders(state, &i, "record").await?;
    let (i, orders) = (&i, &orders);
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let ways = Ways::opened(change.openings(state, i, orders, &records).await?);
        Ok((records, ways))
    };
    paths::before_record(state, plan).await
}

/// The ways of the side of `order` to the listeners that it may have before it: the last certain one and, when that is in doubt,
/// also the active one that it would have been given since.
async fn former_ways(
    records: &Records,
    instance_id: i64,
    order: &Order,
) -> crate::db::Result<Vec<Opening>> {
    let last = wdb::last_listener(instance_id, order.side).await?;
    let mut nodes: Vec<String> = last.into_iter().collect();
    if wdb::is_unresolved(instance_id, order.side).await? {
        let active = wdb::node_records().await?;
        nodes.extend(listener_for(&order.node, &active).map(|l| l.node.clone()));
    }
    Ok(listener_ways(records, &order.node, &nodes))
}

fn listener_ways<'a>(
    records: &Records,
    consumer: &str,
    nodes: impl IntoIterator<Item = &'a String>,
) -> Vec<Opening> {
    let nodes = nodes.into_iter().filter_map(|node| records.node(node));
    let ways = nodes.filter_map(|node| records.listener_way(consumer, node));
    paths::used(records, &ways.collect::<Vec<_>>())
}

/// Retargets an attached Instance's network access without rewriting its app credentials: its web and its worker side each
/// take the one of `listeners` that they pick. [`open_rebind`] comes first.
///
/// A side whose order may have reached its container without an answer is unresolved, and keeps its ways to both listeners past the
/// running Operation ([`wdb::doubt_keeping`]).
pub async fn rebind_websocket(
    state: &AppState,
    i: &Instance,
    listeners: &[wdb::NodeRecord],
    step: &str,
) -> JobResult {
    require_online(state, &i.node).await?;
    let (change, mut orders) = rebind(state, i, listeners, step).await?;
    // [`open_rebind`] opened them. A switch to strict access can have come since.
    let (_, _admission) = Box::pin(change.open_paths(state, i, &orders, step)).await?;
    let left = held_paths::unfinished(i.id).await.map_err(db_err)?;
    for order in &mut orders {
        let (access, nothing) = (order.access.take(), BTreeSet::new());
        order.access = left_access(access, order.side, &order.stored, &left, &nothing);
    }
    if let Some(worker_node) = i.worker_node.as_deref() {
        require_online(state, worker_node).await?;
        let read_step = format!("{step}-worker-read");
        let access = orders[0].access.take();
        orders[0].access =
            web_access_with_split_services(state, i, worker_node, access, &read_step).await?;
    }
    let mut answers = Vec::new();
    for order in &orders {
        let params = change.access_params(&order.access, order.role);
        answers.push(send_rebind(state, i.id, order, params).await?);
    }
    Ok(answers.swap_remove(0))
}

/// Sends the rebind of one side, and records the listener it has then.
async fn send_rebind(
    state: &AppState,
    instance_id: i64,
    order: &Order,
    params: Value,
) -> JobResult {
    let (side, node, access) = (order.side, order.node.as_str(), &order.access);
    let doubt = doubt_rebind(state, instance_id, order).await?;
    let sent = deliver(state, node, &order.step, params).await;
    let answer = sent.map_err(|(error, _)| error)?;
    let deferred = answer.as_ref().is_none_or(is_deferred);
    if deferred {
        let taken_back = doubt.take_back(instance_id, side).await;
        taken_back.map_err(db_err)?;
    }
    let Some(answer) = answer else {
        return Err(orbit_proto::rpc::cancelled());
    };
    bind_answered(instance_id, side, node, access, &answer)
        .await
        .map_err(db_err)?;
    Ok(answer)
}

/// Records, before the rebind of `order` goes out, that its side may take the new listener, with its ways to that one and to the
/// former ones. An Operation that goes on after a Hub restart finds what it recorded then.
async fn doubt_rebind(
    state: &AppState,
    instance_id: i64,
    order: &Order,
) -> Result<wdb::Doubt, super::JobError> {
    let began = format!("{}-listener", order.step);
    if let Some(doubt) = super::load_step(&began).await? {
        return serde_json::from_value(doubt)
            .map_err(|_| "a recorded listener doubt does not read".into());
    }
    let records = Records::load(state, None).await?;
    let next = order.adds.iter().map(|added| &added.node);
    let next = listener_ways(&records, &order.node, next);
    let doubt = crate::db::transaction(async |_| {
        let mut ways = former_ways(&records, instance_id, order).await?;
        ways.extend(next);
        let binding = listener_in(&order.node, &order.access).await?;
        let doubt = wdb::doubt_keeping(instance_id, order.side, &binding, &ways).await?;
        super::record_step(&began, &json!(doubt))
            .await
            .map_err(laravel::Error::msg)?;
        Ok(doubt)
    });
    Ok(doubt.await.map_err(db_err)?)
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
    Box::pin(run_step(state, change, summary, &step, record)).await
}

/// Renders an attached Instance's `.env` keys and whole container access again for its own node from what it attaches
/// now, and has its node apply them as [`run`] does, with the orders named after `step`: a database server it attaches
/// moved to another node (`database:server:transfer`), so each attached database's host is the server's new address.
/// Only keys whose value changed are written and stored, and those that an earlier rewrite may have left in the file
/// ([`unfinished_rewrites`]). Answers as [`run`].
pub async fn rerender(state: &AppState, instance_id: i64, step: &str) -> JobResult {
    let i = idb::get(instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {instance_id} was removed"))?;
    let (env, access) = for_node(&i, &i.node, &state.domain_suffix)
        .await
        .map_err(NodeRenderError::into_op_error)?;
    let mut moved = ddb::targets(i.id).await.map_err(db_err)?;
    let left = held_paths::unfinished(i.id).await.map_err(db_err)?;
    let unknown = unfinished_rewrites(&left, &moved);
    let set: Map<String, Value> = env
        .into_iter()
        .filter(|(k, v)| i.environment.get(k) != Some(v) || unknown.contains(k))
        .collect();
    let application = super::instances::application_of(i.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("Instance {} has no Project", i.id))?;
    // Only the databases whose host or port is written. The others stay where the Instance dials them already.
    moved.retain(|target| {
        ["HOST", "PORT"]
            .iter()
            .any(|field| set.contains_key(&format!("{}_{field}", target.prefix)))
    });
    let adds = database_nodes(&moved, &set_over(&i.environment, &set))
        .await
        .map_err(db_err)?;
    let change = Change {
        instance_id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set,
        forget: Vec::new(),
        access,
        restore_autostart: false,
        restore: Vec::new(),
        adds,
        attaches: None,
    };
    let summary = json!({"instance_id": instance_id});
    let record = || async { Ok(()) };
    Box::pin(run_step(state.clone(), change, summary, step, record)).await
}

/// The keys of the databases in `targets` that an earlier [`rerender`] may have written before it failed, of those that are `left`
/// unfinished. The stored value of such a key does not say what the app has: the server can be back where it was before that.
fn unfinished_rewrites(left: &[Unfinished], targets: &[ddb::Target]) -> BTreeSet<String> {
    let rewrites = left.iter().filter(|left| left.attached.is_none());
    let written: BTreeSet<&String> = rewrites
        .flat_map(|left| &left.written)
        .flat_map(|side| side.values.keys())
        .collect();
    let keys = targets.iter().flat_map(|t| database_keys(&t.prefix));
    keys.filter(|key| written.contains(key)).collect()
}

/// [`run`] with the orders named after `step`. Its future is large, and a move holds it deep in its own: box it.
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
    let id = change.instance_id;
    if let Some(worker_node) = current.worker_node.as_deref() {
        require_online(&state, worker_node).await?;
    }
    let left = held_paths::unfinished(id).await.map_err(db_err)?;
    let mut orders = change.orders(&state, &current, step).await?;
    // An Operation that goes on after a Hub restart had its paths open before it sent anything, and holds them.
    let began = format!("{step}-unfinished");
    let begun = super::load_step(&began).await?.and_then(|id| id.as_i64());
    let (openings, _admission) =
        Box::pin(change.open_paths(&state, &current, &orders, step)).await?;
    // What an unfinished change left has its paths open already, so it is none of those above.
    let settles = change.settles();
    for order in &mut orders {
        order
            .keep_unfinished(id, &state.domain_suffix, &left, &settles)
            .await
            .map_err(db_err)?;
    }
    if let Some(worker_node) = current.worker_node.as_deref() {
        // The worker's own services open with its release, not here.
        let read_step = format!("{step}-worker-read");
        let access = orders[0].access.take();
        orders[0].access =
            web_access_with_split_services(&state, &current, worker_node, access, &read_step)
                .await?;
    }
    let unfinished = match begun {
        Some(_) => begun,
        None => change.begin(&orders, &openings, &began).await?,
    };
    let lines: Vec<_> = left
        .iter()
        .flat_map(|u| &u.written)
        .map(|w| w.values.clone())
        .collect();
    let mut answers = Vec::new();
    for order in &orders {
        let (access, role) = (&order.access, order.role);
        let params = change.params(&order.set, &order.stored, &lines, access, role);
        let side = (id, order.side);
        let sent = write_environment(&state, side, &order.node, access, &order.step, params);
        match Box::pin(sent).await {
            Ok(answer) => answers.push(answer),
            Err((error, unwritten)) => {
                // Nothing of the change is in any file.
                if let Some(unfinished) = unfinished.filter(|_| unwritten && answers.is_empty()) {
                    held_paths::abandon(unfinished).await.map_err(db_err)?;
                }
                return Err(error);
            }
        }
    }
    let env = crate::db::transaction(async |_| {
        let mut env = idb::get(id)
            .await?
            .ok_or_else(|| laravel::Error::msg(format!("instance {id} was removed")))?
            .environment;
        for key in &change.forget {
            env.remove(key);
        }
        let keys: Vec<&str> = change.settles().into_iter().collect();
        held_paths::settle(id, &keys).await?;
        env.extend(change.set);
        record().await?;
        for (order, answer) in orders.iter().zip(&answers) {
            bind_answered(id, order.side, &order.node, &order.access, answer).await?;
        }
        idb::set_environment(id, &env, Utc::now()).await?;
        Ok(env)
    })
    .await
    .map_err(db_err)?;
    let mut answers = answers.into_iter();
    let (out, worker) = (answers.next().unwrap_or_default(), answers.next());
    let mut result = summary;
    result["key_count"] = json!(env.len());
    let changed_of = |report: &Value| {
        matches!(
            report["environment"]["status"].as_str(),
            Some("changed" | "deferred")
        ) || report["access"]["changed"] == true
    };
    // `deferred`: no release serves yet, so the stored keys are the change.
    result["changed"] = json!(changed_of(&out) || worker.as_ref().is_some_and(changed_of));
    result["node"] = out;
    if let Some(worker) = worker {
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
            restore: Vec::new(),
            adds: Vec::new(),
            attaches: None,
        };
        let params = |change: &Change, left: &[Map<String, Value>]| {
            change.params(&change.set, &stored, left, &change.access, None)
        };
        let p = params(&change, &[]);
        assert_eq!(p["access"], json!({"endpoints": []}));
        // A development container is the node's default target; a production Instance names its flavor.
        assert!(p.get("flavor").is_none());
        change.production = true;
        assert_eq!(params(&change, &[])["flavor"], "production");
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

        // What an unfinished change may have left goes too, once for each line. A key to restore names the lines it replaces.
        let left: Map<String, Value> = serde_json::from_value(
            json!({"DB_PASSWORD": "half pw", "DB_HOST": "127.0.0.1", "DB_PORT": "5432"}),
        )
        .unwrap();
        let p = params(&change, &[left.clone(), left.clone()]);
        let removed = p["environment"]["remove"].as_array().unwrap();
        let of = |key: &str| removed.iter().filter(|line| line["key"] == key).count();
        assert_eq!((of("DB_PASSWORD"), of("DB_HOST"), of("DB_PORT")), (2, 1, 1));
        change.forget.clear();
        change.restore = vec!["DB_PASSWORD".into()];
        let p = params(&change, &[left]);
        assert_eq!(
            p["environment"]["set"][1],
            json!({"key": "DB_PASSWORD", "value": "\"old pw\""})
        );
        let over = fingerprint("DB_PASSWORD", "\"half pw\"");
        assert_eq!(
            p["environment"]["remove"],
            json!([{"key": "DB_PASSWORD", "fingerprint": over}])
        );
        // Without a line to replace there is nothing to give back.
        let p = params(&change, &[]);
        assert_eq!(p["environment"]["set"].as_array().unwrap().len(), 1);
        assert!(!p.to_string().contains("half pw"));
    }
}
