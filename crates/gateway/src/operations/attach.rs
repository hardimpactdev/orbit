//! What an Instance attaches: databases under a key prefix and one websocket app (`instance:database:add`,
//! `instance:database:remove`, `instance:websocket:add`, `instance:websocket:remove`).
//!
//! The keys follow Orbit's `DatabaseConnectionEnvProjection` and `WebSocketAppEnvProjection`; the stored values are the
//! Instance's `environment`, as Orbit's `InstanceEnvironmentStore`. Orbit stores and leaves the file to `env:sync`; slice
//! 2 writes `.env` at once, so each change is a short Operation: the node runs `instance.connection_environment` (the
//! container's access to its servers, the keys in `.env`, the units restarted), then the Gateway records the attachment
//! and the stored keys. A failed run records nothing, so the same call can run again.
//!
//! The container's access is the whole set after the change ([`access`]): one ACL rule per attached server (its address
//! and port), and for the websocket app the hosts line `reverb.<suffix>` and the authority that signed Reverb's listener.
//! A server on the Instance's own node is reached at the Instance bridge's address, one on another node at that node's
//! private address (Orbit reaches its servers over WireGuard).
//!
//! A production Instance's change lands in its live release container; with no release yet the node defers it, and the
//! first release takes the stored keys and the same access from its plan ([`current_access`]).

use std::future::Future;
use std::net::Ipv4Addr;

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{JobResult, db_err, require_online, send_action};
use crate::{
    AppState,
    db::{
        databases::{self as ddb, Database, Server},
        instances::{self as idb, Instance},
        websockets::{self as wdb, App},
    },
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

/// Same-data-centre LAN-aware server address selection:
/// - Same node with bridge -> `bridge_address`.
/// - Explicit `network == Some("lan")` -> `lan_address` (if present).
/// - Explicit `network == Some("wireguard")` -> `address`.
/// - Default (`network == None`) -> `lan_address` when `instance_lan_ip` and `lan_address` share a `/24` LAN subnet,
///   else `address`.
pub fn server_address_for_network(
    instance_node: &str,
    instance_lan_ip: Option<&str>,
    server: &Server,
    network: Option<&str>,
) -> Option<Ipv4Addr> {
    let lan = server
        .lan_address
        .as_deref()
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .filter(Ipv4Addr::is_private);
    let wg = server
        .address
        .as_deref()
        .and_then(|s| s.parse::<Ipv4Addr>().ok())
        .filter(Ipv4Addr::is_private);
    match network {
        Some("lan") => lan,
        Some("wireguard") => wg,
        _ => {
            if instance_node == server.node
                && let Some(bridge) = server.bridge_address.as_deref()
            {
                return bridge.parse().ok();
            }
            if let (Some(i_lan), Some(s_lan)) = (
                instance_lan_ip.and_then(|s| s.parse::<Ipv4Addr>().ok()),
                lan,
            ) && crate::db::same_lan_subnet(i_lan, s_lan)
            {
                return Some(s_lan);
            }
            wg
        }
    }
}

/// A database's keys under `prefix` (Orbit's projection for pgsql and redis), with the server at `host`. The password is
/// a secret.
pub fn database_values(
    prefix: &str,
    d: &Database,
    server: &Server,
    host: Ipv4Addr,
) -> Map<String, Value> {
    if d.driver == "redis" {
        let mut out = Map::new();
        out.insert(format!("{prefix}_HOST"), Value::from(host.to_string()));
        out.insert(
            format!("{prefix}_PORT"),
            Value::from(server.port.to_string()),
        );
        if !d.username.is_empty() {
            out.insert(
                format!("{prefix}_USERNAME"),
                Value::from(d.username.clone()),
            );
        }
        if !d.password.is_empty() {
            out.insert(
                format!("{prefix}_PASSWORD"),
                Value::from(d.password.as_str().to_owned()),
            );
        }
        if !d.database.is_empty() {
            out.insert(format!("{prefix}_DB"), Value::from(d.database.clone()));
        }
        return out;
    }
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

/// The websocket node an Instance on `instance_node` uses, from `records` (the nodes that confirmed the app,
/// [`wdb::confirmed`]): its own node when that is one of them, else the first one by name.
pub fn listener_for<'a>(
    instance_node: &str,
    records: &'a [wdb::NodeRecord],
) -> Option<&'a wdb::NodeRecord> {
    records
        .iter()
        .find(|r| r.node == instance_node)
        .or_else(|| records.first())
}

/// The container's access after a change: an ACL rule for each database attachment (its stored `<PREFIX>_HOST` and
/// `<PREFIX>_PORT` in `env`) and, with a websocket app, for Reverb's listener, with the hosts line and the authority
/// that signed the listener.
pub fn access(
    instance_node: &str,
    prefixes: &[String],
    env: &Map<String, Value>,
    listener: Option<&wdb::NodeRecord>,
    suffix: &str,
) -> Value {
    let mut endpoints: Vec<Value> = prefixes
        .iter()
        .filter_map(|p| {
            let host = env
                .get(&format!("{p}_HOST"))?
                .as_str()?
                .parse::<Ipv4Addr>()
                .ok()?;
            let port = env
                .get(&format!("{p}_PORT"))?
                .as_str()?
                .parse::<u16>()
                .ok()?;
            Some(json!({"address": host.to_string(), "port": port}))
        })
        .collect();
    let mut hosts = Vec::new();
    let mut trust = Vec::new();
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
        trust.push(json!({"name": "reverb", "certificate": l.certificate}));
    }
    endpoints.sort_by_key(Value::to_string);
    endpoints.dedup();
    json!({"endpoints": endpoints, "hosts": hosts, "trust": trust})
}

/// The Instance's whole access from what it has attached now ([`access`]): databases, websocket and Node service
/// targets.
pub async fn current_access(i: &Instance, suffix: &str) -> crate::db::Result<Value> {
    current_access_excluding(i, suffix, None).await
}

/// [`current_access`] optionally excluding one Node service target id (used while detaching that target).
pub async fn current_access_excluding(
    i: &Instance,
    suffix: &str,
    exclude_node_service_id: Option<i64>,
) -> crate::db::Result<Value> {
    let prefixes: Vec<String> = ddb::targets(i.id)
        .await?
        .into_iter()
        .map(|t| t.prefix)
        .collect();
    let records = match wdb::target(i.id).await? {
        Some(app) => wdb::confirmed(app.revision).await?,
        None => Vec::new(),
    };
    let mut out = access(
        &i.node,
        &prefixes,
        &i.environment,
        listener_for(&i.node, &records),
        suffix,
    );
    let targets = crate::db::node_services::list_for_instance(i.id).await?;
    if !targets.is_empty()
        && let Some(inst_node) = crate::db::get_node(&i.node).await?
        && let Some(endpoints) = out["endpoints"].as_array_mut()
    {
        for t in targets {
            if Some(t.id) == exclude_node_service_id {
                continue;
            }
            if let (Some(svc_node), Some(proc)) = (
                crate::db::get_node(&t.node).await?,
                crate::db::processes::get_process(t.process_id).await?,
            ) && let Some(port) = u16::try_from(t.port).ok()
                && let Some(addr) = crate::api::instances::node_services::target_endpoint_address(
                    &inst_node, &svc_node, &proc, port,
                )
            {
                endpoints.push(json!({"address": addr.to_string(), "port": port}));
            }
        }
        endpoints.sort_by_key(Value::to_string);
        endpoints.dedup();
    }
    Ok(out)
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
}

impl Change {
    /// The node's params. Values to remove travel as fingerprints only.
    fn params(&self, stored: &Map<String, Value>) -> Value {
        let set: Vec<Value> = self
            .set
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
            "access": self.access,
        });
        if self.production {
            params["flavor"] = json!("production");
        }
        params
    }
}

/// Runs the change on the node, then records it with `record` and stores the keys in one transaction. Answers the node's
/// report (key names only) under `node` and `summary` beside it.
pub async fn run<R>(
    state: AppState,
    change: Change,
    summary: Value,
    record: impl FnOnce() -> R + Send + 'static,
) -> JobResult
where
    R: Future<Output = crate::db::Result<()>> + Send,
{
    require_online(&state, &change.node).await?;
    let current = idb::get(change.instance_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {} was removed", change.instance_id))?;
    let out = send_action(
        &state,
        &change.node,
        action::INSTANCE_CONNECTION_ENVIRONMENT,
        change.params(&current.environment),
    )
    .await?;
    let env = laravel::db::transaction(async |_| {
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
        idb::set_environment(change.instance_id, &env, Utc::now()).await?;
        Ok(env)
    })
    .await
    .map_err(db_err)?;
    let mut result = summary;
    result["key_count"] = json!(env.len());
    // `deferred`: no release serves yet, so the stored keys are the change.
    result["changed"] = json!(
        matches!(
            out["environment"]["status"].as_str(),
            Some("changed" | "deferred")
        ) || out["access"]["changed"] == true
    );
    result["node"] = out;
    Ok(result)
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
                lan_host: None,
                acl_rules: None,
                adopted: false,
                created_at: now,
                updated_at: now,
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
                container_name: None,
                adopted: false,
                default_open: false,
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

    #[laravel::test(app = crate::app::testing)]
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
                certificate: "PEM-A".into(),
                applied_at: Utc::now(),
            },
            wdb::NodeRecord {
                node: "dev".into(),
                epoch: "e".into(),
                revision: 3,
                address: "10.0.0.7".into(),
                bridge_address: Some("10.253.0.1".into()),
                certificate: "PEM-DEV".into(),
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
            "omega",
        );
        assert_eq!(
            a["endpoints"],
            json!([{"address": "10.0.0.9", "port": 5433}, {"address": "10.253.0.1", "port": 5432},
                   {"address": "10.253.0.1", "port": 8443}])
        );
        assert_eq!(
            a["hosts"],
            json!([{"address": "10.253.0.1", "name": "reverb.omega"}])
        );
        assert_eq!(
            a["trust"],
            json!([{"name": "reverb", "certificate": "PEM-DEV"}])
        );
        // Elsewhere the first websocket node by name, at its private address; with nothing attached, nothing.
        assert_eq!(listener_for("far", &records).unwrap().node, "a-ws");
        let none = access("far", &[], &env, None, "omega");
        assert_eq!(none, json!({"endpoints": [], "hosts": [], "trust": []}));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn reverb_keys_point_at_the_private_listener() {
        let app = App {
            id: 1,
            name: "shop".into(),
            app_id: "id".into(),
            key: "key".into(),
            secret: crate::db::encrypt("sec".to_owned()).await.unwrap(),
            credential_generation: 1,
            created_at: Utc::now(),
            revision: 2,
        };
        let v = reverb_values(&app, "omega");
        assert_eq!(v.keys().count(), REVERB_KEYS.len());
        assert_eq!(v["REVERB_HOST"], "reverb.omega");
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
