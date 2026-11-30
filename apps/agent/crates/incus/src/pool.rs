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
    let (pool, _) = client.get(&url)?.ok_or_else(|| Failure::new("incus.pool_missing", input.pool.clone()))?;
    let malformed = |what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if pool["name"] != input.pool.as_str() {
        return Err(malformed("another pool's name"));
    }
    let driver = pool["driver"].as_str().ok_or_else(|| malformed("no driver"))?.to_owned();
    let config = pool["config"]
        .as_object()
        .ok_or_else(|| malformed("no config"))?
        .iter()
        .map(|(key, value)| value.as_str().map(|value| (key.clone(), value.to_owned())))
        .collect::<Option<BTreeMap<_, _>>>()
        .ok_or_else(|| malformed("a config value that is not a string"))?;
    Ok(PoolRead { driver, config })
}
