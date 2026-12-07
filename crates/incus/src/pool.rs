//! `incus.pool.read`: the driver and configuration of one Incus storage pool. It changes nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::api::API_FAILED;
use crate::read::encode;
use crate::{connect, input, resources, Failure};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    #[serde(default)]
    socket: Option<String>,
    pool: String,
    timeout_ms: u64,
}

/// What the read answers, as the receipt's output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct PoolRead {
    /// Incus's storage driver of the pool, such as `zfs`, `btrfs` or `dir`.
    pub driver: String,
    /// The pool's configuration, such as `source` and `zfs.pool_name`.
    pub config: BTreeMap<String, String>,
}

/// Reads one storage pool with `GET /1.0/storage-pools/<pool>`. A pool is global, so the read names no project.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.pool_missing` for a pool Incus does not hold;
/// `incus.api_failed` for any other Incus error or an answer without a string driver, for another pool or with a
/// configuration value that is not a string; `incus.operation_timeout` past the deadline.
pub fn pool_read(raw: &serde_json::Value) -> Result<PoolRead, Failure> {
    let input: Input = input(raw)?;
    resources(&[&input.pool])?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[])?;
    let url = format!("/1.0/storage-pools/{}", encode(&input.pool));
    let (pool, _) = client
        .get(&url)?
        .ok_or_else(|| Failure::new("incus.pool_missing", input.pool.clone()))?;
    let malformed = |what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if pool["name"] != input.pool.as_str() {
        return Err(malformed("another pool's name"));
    }
    let driver = pool["driver"]
        .as_str()
        .ok_or_else(|| malformed("no driver"))?
        .to_owned();
    let config = pool["config"]
        .as_object()
        .ok_or_else(|| malformed("no config"))?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| malformed("a config value that is not a string"))?;
    Ok(PoolRead { driver, config })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EnsureInput {
    #[serde(default)]
    socket: Option<String>,
    pool: String,
    /// The new folder a missing pool's btrfs subvolumes go in, on a btrfs filesystem.
    source: String,
    /// `user.*` keys a new pool carries, such as the owner key of the role that made it.
    #[serde(default)]
    config: BTreeMap<String, String>,
    timeout_ms: u64,
}

/// Makes a missing storage pool with the `btrfs` driver in the folder `source`, which Incus creates, with the `user.*` keys
/// of `config`, and answers 1. A pool
/// that is there answers 0 when its driver is `zfs` or `btrfs`, the two drivers that copy by clone; its source is not
/// compared, as an operator may have made it.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.pool_driver_unsupported` for a pool that is there
/// with another driver; `incus.api_failed` for a request Incus refuses or answers unexpectedly; `incus.operation_timeout`
/// past the deadline; `incus.readback_mismatch` when the new pool does not read back as `btrfs`.
pub fn pool_ensure(raw: &serde_json::Value) -> Result<u32, Failure> {
    let input: EnsureInput = input(raw)?;
    resources(&[&input.pool])?;
    if !crate::plain_path(&input.source) {
        return Err(Failure::new(
            "incus.input_invalid",
            "source is not a plain absolute path",
        ));
    }
    if input.config.keys().any(|key| !key.starts_with("user.")) {
        return Err(Failure::new(
            "incus.input_invalid",
            "config holds a key outside user.*",
        ));
    }
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[])?;
    let url = format!("/1.0/storage-pools/{}", encode(&input.pool));
    let driver = |pool: &serde_json::Value| pool["driver"].as_str().map(str::to_owned);
    if let Some((pool, _)) = client.get(&url)? {
        return match driver(&pool).as_deref() {
            Some("zfs" | "btrfs") => Ok(0),
            other => Err(Failure::new(
                "incus.pool_driver_unsupported",
                format!("{url} uses {other:?}"),
            )),
        };
    }
    let mut config = input.config;
    config.insert("source".to_owned(), input.source);
    let body = serde_json::json!({"name": input.pool, "driver": "btrfs", "config": config});
    client.change("POST", "/1.0/storage-pools", Some(&body), None)?;
    match client.get(&url)? {
        Some((pool, _)) if driver(&pool).as_deref() == Some("btrfs") => Ok(1),
        _ => Err(crate::not_converged(&url)),
    }
}

#[cfg(test)]
mod ensure_tests {
    use serde_json::json;

    use super::pool_ensure;
    use crate::fake::Fake;

    fn order(fake: &Fake) -> serde_json::Value {
        json!({"socket": fake.socket(), "pool": "orbit-instances", "source": "/var/lib/orbit/instance-pool/pool", "timeout_ms": 5000})
    }

    #[test]
    fn a_missing_pool_is_made_with_btrfs_in_the_source_and_a_repeat_answers_zero() {
        let fake = Fake::new();
        assert_eq!(pool_ensure(&order(&fake)), Ok(1));
        let doc = fake
            .doc("/1.0/storage-pools/orbit-instances")
            .expect("the pool");
        assert_eq!(doc["driver"], "btrfs");
        assert_eq!(doc["config"]["source"], "/var/lib/orbit/instance-pool/pool");
        assert_eq!(pool_ensure(&order(&fake)), Ok(0));
    }

    #[test]
    fn a_new_pool_carries_its_owner_key() {
        let fake = Fake::new();
        let mut input = order(&fake);
        input["config"] = json!({"user.orbit.instance-host": "true"});
        assert_eq!(pool_ensure(&input), Ok(1));
        let doc = fake
            .doc("/1.0/storage-pools/orbit-instances")
            .expect("the pool");
        assert_eq!(doc["config"]["user.orbit.instance-host"], "true");
        assert_eq!(doc["config"]["source"], "/var/lib/orbit/instance-pool/pool");
    }

    #[test]
    fn a_pool_that_is_there_must_clone() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-instances",
            json!({"name": "orbit-instances", "driver": "zfs", "config": {}}),
        );
        assert_eq!(pool_ensure(&order(&fake)), Ok(0));
        let fake = Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-instances",
            json!({"name": "orbit-instances", "driver": "dir", "config": {}}),
        );
        assert_eq!(
            pool_ensure(&order(&fake)).map_err(|failure| failure.code),
            Err("incus.pool_driver_unsupported")
        );
    }

    #[test]
    fn the_input_is_refused_before_any_request() {
        let fake = Fake::new();
        for (field, value) in [
            ("source", json!("relative")),
            ("source", json!("/var/../etc")),
            ("pool", json!("a/b")),
            ("driver", json!("dir")),
            ("config", json!({"source": "/elsewhere"})),
        ] {
            let mut input = order(&fake);
            input[field] = value.clone();
            assert_eq!(
                pool_ensure(&input).map_err(|failure| failure.code),
                Err("incus.input_invalid"),
                "{field} {value}"
            );
        }
        assert_eq!(fake.calls().len(), 0, "no request");
    }
}
