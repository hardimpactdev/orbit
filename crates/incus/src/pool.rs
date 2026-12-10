//! `incus.pool.read`: the driver and configuration of one Incus storage pool. It changes nothing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::api::API_FAILED;
use crate::read::encode;
use crate::{connect, resources, Failure};

/// Pool query parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus storage pool name.
    pub pool: String,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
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

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;
const TIB: u64 = 1024 * GIB;
const PIB: u64 = 1024 * TIB;

/// Formats a byte count into an Incus storage size string (for example `5GiB`, `1536MiB`, or
/// exact `<n>B`).
#[must_use]
pub fn format_pool_size(bytes: u64) -> String {
    if bytes > 0 && bytes.is_multiple_of(GIB) {
        format!("{}GiB", bytes / GIB)
    } else if bytes > 0 && bytes.is_multiple_of(MIB) {
        format!("{}MiB", bytes / MIB)
    } else if bytes > 0 && bytes.is_multiple_of(KIB) {
        format!("{}KiB", bytes / KIB)
    } else {
        format!("{bytes}B")
    }
}

/// Parses an Incus storage size string (for example `"5GiB"`, `"5120MiB"`, `"1.5GiB"`, or
/// `"5368709120B"`) into a positive byte count. Returns `None` for zero, invalid syntax, unknown
/// units, or overflow.
#[must_use]
pub fn parse_pool_size(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let unit_start = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(unit_start);
    if num.is_empty() {
        return None;
    }
    let multiplier: u64 = match unit.trim() {
        "" | "B" | "b" => 1,
        "KiB" | "kib" => KIB,
        "MiB" | "mib" => MIB,
        "GiB" | "gib" => GIB,
        "TiB" | "tib" => TIB,
        "PiB" | "pib" => PIB,
        "kB" | "KB" | "kb" => 1_000,
        "MB" | "mb" => 1_000_000,
        "GB" | "gb" => 1_000_000_000,
        "TB" | "tb" => 1_000_000_000_000,
        "PB" | "pb" => 1_000_000_000_000_000,
        _ => return None,
    };
    let bytes = if let Some((whole_str, frac_str)) = num.split_once('.') {
        if whole_str.is_empty()
            || frac_str.is_empty()
            || frac_str.contains('.')
            || frac_str.len() > 9
        {
            return None;
        }
        let whole: u64 = whole_str.parse().ok()?;
        let frac: u64 = frac_str.parse().ok()?;
        let scale = 10_u128.checked_pow(u32::try_from(frac_str.len()).ok()?)?;
        let whole_bytes = u128::from(whole).checked_mul(u128::from(multiplier))?;
        let frac_bytes = u128::from(frac).checked_mul(u128::from(multiplier))? / scale;
        u64::try_from(whole_bytes.checked_add(frac_bytes)?).ok()?
    } else {
        let whole: u64 = num.parse().ok()?;
        whole.checked_mul(multiplier)?
    };
    (bytes > 0).then_some(bytes)
}

fn parse_pool_read(
    url: &str,
    expected_name: &str,
    pool: &serde_json::Value,
) -> Result<PoolRead, Failure> {
    let malformed = |what: &str| Failure::new(API_FAILED, format!("{url}: {what}"));
    if pool["name"] != expected_name {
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

/// Reads one storage pool with `GET /1.0/storage-pools/<pool>`. A pool is global, so the read names no project.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.pool_missing` for a pool Incus does not hold;
/// `incus.api_failed` for any other Incus error or an answer without a string driver, for another pool or with a
/// configuration value that is not a string; `incus.operation_timeout` past the deadline.
pub fn pool_read(input: &Input) -> Result<PoolRead, Failure> {
    resources(&[&input.pool])?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[])?;
    let url = format!("/1.0/storage-pools/{}", encode(&input.pool));
    let (pool, _) = client
        .get(&url)?
        .ok_or_else(|| Failure::new("incus.pool_missing", input.pool.clone()))?;
    parse_pool_read(&url, &input.pool, &pool)
}

/// Bytes reported for an Incus storage pool by its storage driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[non_exhaustive]
pub struct PoolSpace {
    /// Total space the driver reports for this pool.
    pub total: u64,
    /// Space the driver reports in use.
    pub used: u64,
}

impl crate::Local {
    /// Reads the pool's byte counts with `GET /1.0/storage-pools/<pool>/resources`.
    ///
    /// # Errors
    ///
    /// Returns an error if the pool name is invalid or Incus cannot report its space.
    pub fn pool_space(
        &self,
        pool: &str,
        deadline: std::time::Instant,
    ) -> Result<PoolSpace, Failure> {
        #[derive(Deserialize)]
        struct PoolResources {
            space: PoolSpace,
        }

        resources(&[pool])?;
        let path = format!("/1.0/storage-pools/{}/resources", encode(pool));
        let resources: PoolResources = self.query(&path, deadline)?;
        Ok(resources.space)
    }
}

fn default_driver() -> String {
    "btrfs".to_owned()
}

/// Whether `source` is a ZFS child dataset (`<pool>/<dataset>...`), never a bare root zpool.
fn valid_zfs_child_dataset(source: &str) -> bool {
    let mut segments = source.split('/');
    let Some(first) = segments.next() else {
        return false;
    };
    let Some(second) = segments.next() else {
        return false;
    };
    let ok = |seg: &str| {
        !seg.is_empty()
            && seg != "."
            && seg != ".."
            && seg.as_bytes()[0].is_ascii_alphanumeric()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    };
    (3..=200).contains(&source.len()) && ok(first) && ok(second) && segments.all(ok)
}

/// Pool request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnsureInput {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus storage pool name.
    pub pool: String,
    /// The storage driver to create when the pool is missing: `btrfs` (default) or `zfs`.
    #[serde(default = "default_driver")]
    pub driver: String,
    /// For directory-backed `btrfs`, the new absolute folder a missing pool's subvolumes go in
    /// (mutually exclusive with `size`). For `zfs`, the child ZFS dataset (`<parent>/<name>`)
    /// Incus creates the pool on.
    #[serde(default)]
    pub source: Option<String>,
    /// For Incus-managed file-backed `btrfs`, the loop image size (for example `"5GiB"`),
    /// mutually exclusive with `source`. Must be `None` for `zfs`.
    #[serde(default)]
    pub size: Option<String>,
    /// `user.*` keys a new pool carries, such as the owner key of the role that made it.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
}

/// Makes a missing storage pool with `driver` (`btrfs` or `zfs`) using either `source` or (for
/// file-backed `btrfs`) `size`, with the `user.*` keys of `config`, and answers 1. A pool that is
/// there answers 0 when its driver is `zfs` or `btrfs`, the two drivers that copy by clone; its
/// source is not compared, as an operator may have made it.
///
/// # Errors
///
/// `incus.input_invalid` for an input outside the admitted shape; `incus.pool_driver_unsupported` for a pool that is there
/// with another driver; `incus.api_failed` for a request Incus refuses or answers unexpectedly; `incus.operation_timeout`
/// past the deadline; `incus.not_converged` when the new pool does not read back with `driver`.
pub fn pool_ensure(input: &EnsureInput) -> Result<u32, Failure> {
    resources(&[&input.pool])?;
    match input.driver.as_str() {
        "btrfs" => match (input.source.as_deref(), input.size.as_deref()) {
            (Some(source), None) => {
                if !crate::plain_path(source) {
                    return Err(Failure::new(
                        "incus.input_invalid",
                        "source is not a plain absolute path",
                    ));
                }
            }
            (None, Some(size)) => {
                if parse_pool_size(size).is_none() {
                    return Err(Failure::new(
                        "incus.input_invalid",
                        "size is not a valid positive byte size",
                    ));
                }
            }
            (Some(_), Some(_)) => {
                return Err(Failure::new(
                    "incus.input_invalid",
                    "btrfs pool cannot set both source and size",
                ));
            }
            (None, None) => {
                return Err(Failure::new(
                    "incus.input_invalid",
                    "btrfs pool requires either source or size",
                ));
            }
        },
        "zfs" => {
            if input.size.is_some() {
                return Err(Failure::new(
                    "incus.input_invalid",
                    "zfs pool does not accept size",
                ));
            }
            if !input.source.as_deref().is_some_and(valid_zfs_child_dataset) {
                return Err(Failure::new(
                    "incus.input_invalid",
                    "source is not a child ZFS dataset (<parent>/<dataset>)",
                ));
            }
        }
        other => {
            return Err(Failure::new(
                "incus.input_invalid",
                format!("driver {other:?} must be btrfs or zfs"),
            ));
        }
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
    let mut config = input.config.clone();
    if let Some(source) = &input.source {
        config.insert("source".to_owned(), source.clone());
    }
    if let Some(size) = &input.size {
        config.insert("size".to_owned(), size.clone());
    }
    let body = serde_json::json!({"name": input.pool, "driver": input.driver, "config": config});
    client.change("POST", "/1.0/storage-pools", Some(&body), None)?;
    match client.get(&url)? {
        Some((pool, _)) if driver(&pool).as_deref() == Some(input.driver.as_str()) => Ok(1),
        _ => Err(crate::not_converged(&url)),
    }
}

/// Pool resize request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResizeInput {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus storage pool name.
    pub pool: String,
    /// Target pool size string accepted by Incus (for example `"10GiB"` or `"10737418240B"`).
    pub size: String,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
}

/// Updates `config.size` on an existing Incus storage pool via `PATCH /1.0/storage-pools/<pool>`
/// under its current `ETag`, then reads back the pool to verify the new size.
///
/// # Errors
///
/// `incus.input_invalid` for an invalid pool name or size; `incus.pool_missing` when the pool does
/// not exist; `incus.api_failed` if Incus refuses the resize; `incus.operation_timeout` past the
/// deadline; `incus.not_converged` when the pool does not read back with the requested size.
pub fn pool_resize(input: &ResizeInput) -> Result<PoolRead, Failure> {
    resources(&[&input.pool])?;
    let target_bytes = parse_pool_size(&input.size).ok_or_else(|| {
        Failure::new(
            "incus.input_invalid",
            "size is not a valid positive byte size",
        )
    })?;
    let client = connect(input.socket.as_deref(), input.timeout_ms, &[])?;
    let url = format!("/1.0/storage-pools/{}", encode(&input.pool));
    let (_, etag) = client
        .get(&url)?
        .ok_or_else(|| Failure::new("incus.pool_missing", input.pool.clone()))?;
    let body = serde_json::json!({ "config": { "size": input.size } });
    client.change("PATCH", &url, Some(&body), etag.as_deref())?;
    let (after, _) = client
        .get(&url)?
        .ok_or_else(|| crate::not_converged(&url))?;
    let read = parse_pool_read(&url, &input.pool, &after)?;
    if read.config.get("size").and_then(|s| parse_pool_size(s)) != Some(target_bytes) {
        return Err(crate::not_converged(&url));
    }
    Ok(read)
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
        assert_eq!(incus_fixture!(pool_ensure, &order(&fake)), Ok(1));
        let doc = fake
            .doc("/1.0/storage-pools/orbit-instances")
            .expect("the pool");
        assert_eq!(doc["driver"], "btrfs");
        assert_eq!(doc["config"]["source"], "/var/lib/orbit/instance-pool/pool");
        assert_eq!(incus_fixture!(pool_ensure, &order(&fake)), Ok(0));
    }

    #[test]
    fn a_new_pool_carries_its_owner_key() {
        let fake = Fake::new();
        let mut input = order(&fake);
        input["config"] = json!({"user.orbit.instance-host": "true"});
        assert_eq!(incus_fixture!(pool_ensure, &input), Ok(1));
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
        assert_eq!(incus_fixture!(pool_ensure, &order(&fake)), Ok(0));
        let fake = Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-instances",
            json!({"name": "orbit-instances", "driver": "dir", "config": {}}),
        );
        assert_eq!(
            incus_fixture!(pool_ensure, &order(&fake)).map_err(|failure| failure.code),
            Err("incus.pool_driver_unsupported")
        );
    }

    #[test]
    fn a_missing_zfs_pool_is_made_on_a_child_dataset_with_its_owner_key() {
        let fake = Fake::new();
        let input = json!({
            "socket": fake.socket(),
            "pool": "omega-instances",
            "driver": "zfs",
            "source": "fast/omega-instances",
            "config": {"user.orbit-omega.instance-host": "true"},
            "timeout_ms": 5000,
        });
        assert_eq!(incus_fixture!(pool_ensure, &input), Ok(1));
        let doc = fake
            .doc("/1.0/storage-pools/omega-instances")
            .expect("the zfs pool");
        assert_eq!(doc["driver"], "zfs");
        assert_eq!(doc["config"]["source"], "fast/omega-instances");
        assert_eq!(doc["config"]["user.orbit-omega.instance-host"], "true");
        assert_eq!(incus_fixture!(pool_ensure, &input), Ok(0));
    }

    #[test]
    fn zfs_pool_refuses_bare_zpool_and_bad_dataset_names() {
        let fake = Fake::new();
        for source in [
            "fast",
            "/fast/omega-instances",
            "fast/",
            "fast//omega",
            "fast/../other",
            "fast/a b",
        ] {
            let input = json!({
                "socket": fake.socket(),
                "pool": "omega-instances",
                "driver": "zfs",
                "source": source,
                "timeout_ms": 5000,
            });
            assert_eq!(
                incus_fixture!(pool_ensure, &input).map_err(|failure| failure.code),
                Err("incus.input_invalid"),
                "source {source:?}"
            );
        }
        assert_eq!(fake.calls().len(), 0, "no request");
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
                incus_fixture!(pool_ensure, &input).map_err(|failure| failure.code),
                Err("incus.input_invalid"),
                "{field} {value}"
            );
        }
        assert_eq!(fake.calls().len(), 0, "no request");
    }

    #[test]
    fn file_backed_btrfs_pool_is_created_with_size_and_no_source() {
        let fake = Fake::new();
        let input = json!({
            "socket": fake.socket(),
            "pool": "orbit-releases",
            "driver": "btrfs",
            "size": "5GiB",
            "config": {"user.orbit.instance-host": "true"},
            "timeout_ms": 5000,
        });
        assert_eq!(incus_fixture!(pool_ensure, &input), Ok(1));
        let doc = fake
            .doc("/1.0/storage-pools/orbit-releases")
            .expect("file-backed btrfs pool");
        assert_eq!(doc["driver"], "btrfs");
        assert_eq!(doc["config"]["size"], "5GiB");
        assert_eq!(
            doc["config"]["source"],
            "/var/lib/incus/disks/orbit-releases.img"
        );
        assert_eq!(doc["config"]["user.orbit.instance-host"], "true");
        assert_eq!(incus_fixture!(pool_ensure, &input), Ok(0));
    }

    #[test]
    fn pool_resize_patches_config_size_and_reads_back() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-releases",
            json!({
                "name": "orbit-releases",
                "driver": "btrfs",
                "config": {
                    "source": "/var/lib/incus/disks/orbit-releases.img",
                    "size": "5GiB",
                    "user.orbit.instance-host": "true",
                }
            }),
        );
        fake.insert(
            "/1.0/storage-pools/orbit-releases/resources",
            json!({"space": {"total": 5_368_709_120_u64, "used": 100_000_000_u64}}),
        );
        let resize = json!({
            "socket": fake.socket(),
            "pool": "orbit-releases",
            "size": "10GiB",
            "timeout_ms": 5000,
        });
        let updated = incus_fixture!(super::pool_resize, &resize).expect("resized pool");
        assert_eq!(updated.driver, "btrfs");
        assert_eq!(
            updated.config.get("size").map(String::as_str),
            Some("10GiB")
        );
        assert!(fake.calls().iter().any(|call| call.method == "PATCH"
            && call.target == "/1.0/storage-pools/orbit-releases"
            && call.if_match.is_some()));
        let resources = fake
            .doc("/1.0/storage-pools/orbit-releases/resources")
            .expect("resources");
        assert_eq!(resources["space"]["total"], 10_737_418_240_u64);
    }

    #[test]
    fn pool_size_formats_and_parses_incus_units() {
        assert_eq!(super::format_pool_size(1024 * 1024 * 1024), "1GiB");
        assert_eq!(super::format_pool_size(5 * 1024 * 1024 * 1024), "5GiB");
        assert_eq!(super::format_pool_size(1536 * 1024 * 1024), "1536MiB");
        assert_eq!(super::format_pool_size(1_073_741_825), "1073741825B");

        assert_eq!(super::parse_pool_size("5GiB"), Some(5 * 1024 * 1024 * 1024));
        assert_eq!(super::parse_pool_size("1GiB"), Some(1024 * 1024 * 1024));
        assert_eq!(super::parse_pool_size("1.5GiB"), Some(1536 * 1024 * 1024));
        assert_eq!(super::parse_pool_size("5368709120B"), Some(5_368_709_120));
        assert_eq!(super::parse_pool_size("5GB"), Some(5_000_000_000));
        assert_eq!(super::parse_pool_size("0GiB"), None);
        assert_eq!(super::parse_pool_size(""), None);
        assert_eq!(super::parse_pool_size("5XB"), None);
    }
}
