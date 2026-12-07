//! What an Instance attaches: databases under a key prefix and one websocket app (`instance:database:add`,
//! `instance:database:remove`, `instance:websocket:add`, `instance:websocket:remove`).
//!
//! The keys follow Orbit's `DatabaseConnectionEnvProjection` and `WebSocketAppEnvProjection`; the stored values are the
//! Instance's `environment`, as Orbit's `InstanceEnvironmentStore`. Orbit stores and leaves the file to `env:sync`; slice
//! 2 writes `.env` at once, so each change is a short Operation: the node runs `instance.connection_environment` (the
//! container's path to the server, the keys in `.env`, the units restarted), then the Gateway records the attachment and
//! the stored keys. A failed run records nothing, so the same call can run again.

use std::collections::BTreeMap;
use std::future::Future;

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{JobResult, db_err, require_online, send_action};
use crate::{
    AppState,
    db::{
        databases::{Database, Server},
        instances as idb,
        websockets::App,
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

/// A PostgreSQL database's keys under `prefix` (Orbit's projection for pgsql). The container reaches the server at
/// `127.0.0.1:<port>` through its proxy device ([`database_path`]). The password is a secret.
pub fn database_values(prefix: &str, d: &Database, server: &Server) -> Map<String, Value> {
    let values = [
        ("CONNECTION", d.driver.clone()),
        ("HOST", "127.0.0.1".to_owned()),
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

/// The container's path to a server: a proxy device per server port.
pub fn database_path(server: &Server, present: bool) -> Value {
    json!({"name": format!("database-{}", server.port), "port": server.port, "present": present})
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
    /// The application folder, which holds `.env`.
    pub application: String,
    /// Keys to write and store. Secrets.
    pub set: Map<String, Value>,
    /// Keys to remove from the store and, where Orbit wrote them, from `.env`.
    pub forget: Vec<String>,
    /// Every container path the change touches.
    pub paths: Vec<Value>,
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
        json!({
            "instance_id": self.instance_id,
            "application": self.application,
            "environment": {"set": set, "remove": remove},
            "paths": self.paths,
        })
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
    require_online(&change.node).await?;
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
    result["changed"] = json!(
        out["environment"]["status"] == "changed"
            || !out["paths"].as_array().is_none_or(Vec::is_empty)
    );
    result["node"] = out;
    Ok(result)
}

/// The prefixes of an Instance's database attachments, by server port: the container paths they need.
pub async fn ports_in_use(instance_id: i64) -> crate::db::Result<BTreeMap<String, i64>> {
    let mut out = BTreeMap::new();
    for t in crate::db::databases::targets(instance_id).await? {
        if let Some(server) = crate::db::databases::get_server_by_id(t.database.server_id).await? {
            out.insert(t.prefix, server.port);
        }
    }
    Ok(out)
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
            },
            Server {
                id: 1,
                slug: "pg".into(),
                driver: "pgsql".into(),
                node: "dev".into(),
                tag: "18".into(),
                port: 5433,
                status: "active".into(),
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
    async fn database_keys_reach_the_server_through_the_container_proxy() {
        let (d, s) = database().await;
        let v = database_values("REPORTING", &d, &s);
        assert_eq!(
            Value::Object(v.clone()),
            json!({"REPORTING_CONNECTION": "pgsql", "REPORTING_HOST": "127.0.0.1", "REPORTING_PORT": "5433",
                   "REPORTING_DATABASE": "shop_dev", "REPORTING_USERNAME": "shop_dev", "REPORTING_PASSWORD": "pw"})
        );
        assert_eq!(
            v.keys().cloned().collect::<std::collections::BTreeSet<_>>(),
            database_keys("REPORTING").into_iter().collect()
        );
        assert_eq!(
            database_path(&s, true),
            json!({"name": "database-5433", "port": 5433, "present": true})
        );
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
        let change = Change {
            instance_id: 3,
            node: "dev".into(),
            application: "/srv/workspace".into(),
            set: serde_json::from_value(json!({"REVERB_HOST": "reverb.orbit"})).unwrap(),
            forget: vec!["DB_PASSWORD".into(), "DB_HOST".into(), "DB_PORT".into()],
            paths: vec![],
        };
        let p = change.params(&stored);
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
