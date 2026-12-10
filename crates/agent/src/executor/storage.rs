//! `node.pool_expand`: online expansion of an Incus-managed file-backed Btrfs storage pool.

use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_incus::{Local, PoolQuery, PoolRead, PoolResizeRequest};
use orbit_proto::{
    ActionError,
    role_settings::MIN_RELEASE_POOL_SIZE_BYTES,
    storage::{PoolExpandRequest, PoolExpandResult},
};
use serde_json::Value;

use super::{Context, role, roles};

/// Free space safety buffer required on the host filesystem holding the loop image (512 MiB), so
/// creating or expanding a pool can never accidentally fill host `/`.
pub const HOST_FS_SAFETY_BUFFER_BYTES: u64 = 512 * 1024 * 1024;

/// Default directory where Incus stores managed file-backed loop storage images.
pub const INCUS_DISKS_DIR: &str = "/var/lib/incus/disks";

/// Whether `source` matches Incus's managed loop-image path convention (`.../disks/<pool>.img`).
#[must_use]
pub fn is_incus_managed_loop_source(pool: &str, source: &str) -> bool {
    source.starts_with('/') && source.ends_with(&format!("/disks/{pool}.img"))
}

/// Whether `pool` is an Incus-managed file-backed Btrfs loop pool (e.g.
/// `/var/lib/incus/disks/orbit-releases.img` with a configured `size`).
#[must_use]
pub fn is_file_backed_btrfs(pool_name: &str, pool: &PoolRead) -> bool {
    pool.driver == "btrfs"
        && pool
            .config
            .get("source")
            .is_some_and(|src| is_incus_managed_loop_source(pool_name, src))
        && pool
            .config
            .get("size")
            .and_then(|size| orbit_incus::parse_pool_size(size))
            .is_some()
}

/// Walks up from `path` (starting at its parent when `path` is not an existing directory) to find
/// the nearest existing directory so `statvfs` inspects the mount holding the pool image.
fn existing_ancestor_dir(path: &Path) -> &Path {
    let mut cur = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or_else(|| Path::new("/"))
    };
    while !cur.exists() {
        let Some(parent) = cur.parent() else {
            return Path::new("/");
        };
        if parent == cur {
            return Path::new("/");
        }
        cur = parent;
    }
    cur
}

/// Returns available non-privileged bytes on the filesystem containing `path`.
pub fn host_available_bytes(path: &Path) -> Result<u64, String> {
    let dir = existing_ancestor_dir(path);
    let stat =
        rustix::fs::statvfs(dir).map_err(|err| format!("statvfs {}: {err}", dir.display()))?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Returns actual disk bytes currently allocated to `path` (`st_blocks * 512`), accounting for
/// sparse holes in loop image files. Returns `0` if `path` does not exist yet (which conservatively
/// requires the full target size on the host filesystem).
pub fn file_allocated_bytes(path: &Path) -> Result<u64, String> {
    match std::fs::metadata(path) {
        Ok(meta) => Ok(meta.blocks().saturating_mul(512)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(format!("stat {}: {err}", path.display())),
    }
}

/// Verifies the host filesystem holding `image_path` has enough available space to back a
/// file-backed Btrfs image of `target_bytes` (accounting for `allocated_bytes` already committed
/// on disk for a sparse file) plus [`HOST_FS_SAFETY_BUFFER_BYTES`].
pub fn ensure_host_space_for_pool(
    pool: &str,
    image_path: &Path,
    target_bytes: u64,
    allocated_bytes: u64,
    host_free: impl Fn(&Path) -> Result<u64, String>,
) -> Result<(), ActionError> {
    let additional = target_bytes.saturating_sub(allocated_bytes);
    let required = additional.saturating_add(HOST_FS_SAFETY_BUFFER_BYTES);
    let host_dir = existing_ancestor_dir(image_path);
    let available = host_free(host_dir)
        .map_err(|err| ActionError::coded("storage.host_space_unreadable", err))?;
    if available < required {
        return Err(ActionError::coded(
            "storage.insufficient_host_space",
            format!(
                "pool {pool} target size {target_bytes} bytes ({allocated_bytes} bytes currently \
                 allocated on disk) requires {required} bytes free (including \
                 {HOST_FS_SAFETY_BUFFER_BYTES} bytes safety buffer) on {}, but only {available} \
                 bytes are available",
                host_dir.display()
            ),
        ));
    }
    Ok(())
}

/// Validates and expands an Incus-managed file-backed Btrfs storage pool online via the Incus API.
///
/// Enforces:
/// - pool exists, uses the `btrfs` driver, and is backed by an Incus-managed loop image
///   (`.../disks/<pool>.img` with configured `size`)
/// - `target_bytes` is at least [`MIN_RELEASE_POOL_SIZE_BYTES`] and strictly greater than the
///   current pool size (shrinking is never attempted)
/// - the host filesystem holding the loop image has at least
///   `(target_bytes - allocated_bytes) + HOST_FS_SAFETY_BUFFER_BYTES` available bytes (accounting
///   for sparse `.img` allocation so overcommit cannot exhaust host `/`)
/// - `/1.0/storage-pools/<pool>/resources` reports increased total space after `PATCH`
pub fn expand_btrfs_pool_with(
    socket: Option<&str>,
    pool: &str,
    target_bytes: u64,
    host_free: impl Fn(&Path) -> Result<u64, String>,
    file_allocated: impl Fn(&Path) -> Result<u64, String>,
) -> Result<PoolExpandResult, ActionError> {
    if target_bytes < MIN_RELEASE_POOL_SIZE_BYTES {
        return Err(ActionError::coded(
            "storage.input_invalid",
            format!("size must be at least {MIN_RELEASE_POOL_SIZE_BYTES} bytes (1 GiB)"),
        ));
    }

    let existing = orbit_incus::pool_read(&PoolQuery {
        socket: socket.map(str::to_owned),
        pool: pool.to_owned(),
        timeout_ms: 30_000,
    })
    .map_err(|failure| match failure.code {
        "incus.pool_missing" => ActionError::coded(
            "storage.pool_missing",
            format!("storage pool {pool} does not exist"),
        ),
        _ => ActionError::coded(
            "storage.incus_failed",
            format!("{}: {}", failure.code, failure.detail),
        ),
    })?;

    if existing.driver != "btrfs" {
        return Err(ActionError::coded(
            "storage.pool_driver_unsupported",
            format!(
                "storage pool {pool} uses driver {}; only file-backed btrfs pools can be expanded",
                existing.driver
            ),
        ));
    }

    let source = existing
        .config
        .get("source")
        .filter(|src| is_incus_managed_loop_source(pool, src))
        .ok_or_else(|| {
            ActionError::coded(
                "storage.pool_not_file_backed",
                format!("storage pool {pool} is not an Incus-managed file-backed btrfs pool"),
            )
        })?;
    let configured_bytes = existing
        .config
        .get("size")
        .and_then(|size| orbit_incus::parse_pool_size(size))
        .ok_or_else(|| {
            ActionError::coded(
                "storage.pool_not_file_backed",
                format!("storage pool {pool} has no configured loop image size"),
            )
        })?;

    let local = socket.map_or_else(Local::default, Local::at);
    let before = local
        .pool_space(pool, Instant::now() + Duration::from_secs(30))
        .map_err(|failure| {
            ActionError::coded(
                "storage.incus_failed",
                format!("{}: {}", failure.code, failure.detail),
            )
        })?;

    let current_size_bytes = configured_bytes.max(before.total);
    if target_bytes <= configured_bytes || target_bytes <= before.total {
        return Err(ActionError::coded(
            "storage.pool_shrink_unsupported",
            format!(
                "target size {target_bytes} bytes must be strictly greater than current pool size \
                 {current_size_bytes} bytes; shrinking a btrfs pool is not supported"
            ),
        ));
    }

    let source_path = Path::new(source);
    let allocated_bytes = file_allocated(source_path)
        .map_err(|err| ActionError::coded("storage.host_space_unreadable", err))?;
    ensure_host_space_for_pool(pool, source_path, target_bytes, allocated_bytes, host_free)?;

    let size_str = orbit_incus::format_pool_size(target_bytes);
    orbit_incus::pool_resize(&PoolResizeRequest {
        socket: socket.map(str::to_owned),
        pool: pool.to_owned(),
        size: size_str,
        timeout_ms: 120_000,
    })
    .map_err(|failure| {
        ActionError::coded(
            "storage.incus_failed",
            format!("{}: {}", failure.code, failure.detail),
        )
    })?;

    let after = local
        .pool_space(pool, Instant::now() + Duration::from_secs(30))
        .map_err(|failure| {
            ActionError::coded(
                "storage.incus_failed",
                format!("{}: {}", failure.code, failure.detail),
            )
        })?;
    if after.total <= before.total {
        return Err(ActionError::coded(
            "storage.expand_unverified",
            format!(
                "storage pool {pool} reported total space did not increase after resize ({} -> {} bytes)",
                before.total, after.total
            ),
        ));
    }

    Ok(PoolExpandResult {
        pool: pool.to_owned(),
        driver: existing.driver,
        previous_size_bytes: configured_bytes,
        new_size_bytes: target_bytes,
        used_bytes: after.used,
        total_bytes: after.total,
    })
}

/// Persists `release_pool_size` in `<state>/role-settings.json` and updates an in-sync `app-prod`
/// role mark so `node:pool:expand` leaves the node with zero drift.
fn sync_release_pool_size_setting(
    base: &roles::Settings,
    effective: &roles::Settings,
    new_size_bytes: u64,
) -> Result<(), String> {
    let mut rs = effective.role_settings.clone().unwrap_or_default();
    if rs.release_pool_size == Some(new_size_bytes) {
        return Ok(());
    }
    let old_digest = roles::check::plan_digest(&roles::install("app-prod", effective));
    let prod_in_sync = role::applied(effective, "app-prod").as_deref() == Some(old_digest.as_str());
    rs.release_pool_size = Some(new_size_bytes);
    base.save_role_settings(&rs)?;
    if prod_in_sync {
        let updated = base.with_role_settings(&rs);
        let new_digest = roles::check::plan_digest(&roles::install("app-prod", &updated));
        role::record_applied(&updated, "app-prod", &new_digest)?;
    }
    Ok(())
}

/// `node.pool_expand`: expands an Incus-managed file-backed Btrfs pool online.
pub fn expand_pool(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let req: PoolExpandRequest = serde_json::from_value(params.clone()).map_err(|err| {
        ActionError::coded("storage.input_invalid", format!("invalid params: {err}"))
    })?;
    req.validate()
        .map_err(|err| ActionError::coded("storage.input_invalid", err.to_string()))?;

    let _lock = role::lock(&ctx.roles)?;
    let effective = ctx.roles.effective();
    let release_pool = roles::instances::pool(&effective, roles::runtime::Flavor::Production);
    let pool = req.pool.unwrap_or_else(|| release_pool.clone());

    let result = expand_btrfs_pool_with(
        None,
        &pool,
        req.size,
        host_available_bytes,
        file_allocated_bytes,
    )?;
    if result.pool == release_pool {
        sync_release_pool_size_setting(&ctx.roles, &effective, result.new_size_bytes)?;
    }

    serde_json::to_value(result).map_err(|err| ActionError::from(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_incus::fake::Fake;
    use serde_json::json;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn seed_file_backed_btrfs(fake: &Fake, pool: &str, size_gib: u64, used_bytes: u64) {
        fake.insert(
            &format!("/1.0/storage-pools/{pool}"),
            json!({
                "name": pool,
                "driver": "btrfs",
                "config": {
                    "source": format!("/var/lib/incus/disks/{pool}.img"),
                    "size": format!("{size_gib}GiB"),
                    "user.orbit.instance-host": "true",
                }
            }),
        );
        fake.insert(
            &format!("/1.0/storage-pools/{pool}/resources"),
            json!({"space": {"total": size_gib * GIB, "used": used_bytes}}),
        );
    }

    #[test]
    fn expands_file_backed_btrfs_pool_and_verifies_resources() {
        let fake = Fake::new();
        seed_file_backed_btrfs(&fake, "orbit-releases", 5, 800 * 1024 * 1024);

        let result = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "orbit-releases",
            10 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(GIB),
        )
        .expect("expand succeeds");

        assert_eq!(result.pool, "orbit-releases");
        assert_eq!(result.driver, "btrfs");
        assert_eq!(result.previous_size_bytes, 5 * GIB);
        assert_eq!(result.new_size_bytes, 10 * GIB);
        assert_eq!(result.total_bytes, 10 * GIB);
        assert_eq!(result.used_bytes, 800 * 1024 * 1024);
        assert!(fake.calls().iter().any(|c| c.method == "PATCH"
            && c.target == "/1.0/storage-pools/orbit-releases"
            && c.body["config"]["size"] == "10GiB"));
    }

    #[test]
    fn rejects_missing_non_btrfs_and_non_incus_managed_pools() {
        let fake = Fake::new();
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "orbit-releases",
            10 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(0),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.pool_missing");

        // Non-btrfs (ZFS) rejected before any PATCH.
        fake.insert(
            "/1.0/storage-pools/zfs-pool",
            json!({
                "name": "zfs-pool",
                "driver": "zfs",
                "config": {"source": "fast/orbit-releases"}
            }),
        );
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "zfs-pool",
            10 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(0),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.pool_driver_unsupported");

        // Directory-backed btrfs (nested host) rejected.
        fake.insert(
            "/1.0/storage-pools/dir-btrfs",
            json!({
                "name": "dir-btrfs",
                "driver": "btrfs",
                "config": {"source": "/var/lib/orbit/releases-pool/pool"}
            }),
        );
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "dir-btrfs",
            10 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(0),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.pool_not_file_backed");

        // Unmanaged .img file outside Incus's `/disks/<pool>.img` convention is rejected.
        fake.insert(
            "/1.0/storage-pools/custom-img",
            json!({
                "name": "custom-img",
                "driver": "btrfs",
                "config": {
                    "source": "/srv/custom/custom-img.img",
                    "size": "5GiB",
                }
            }),
        );
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "custom-img",
            10 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(0),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.pool_not_file_backed");

        // Mismatched pool filename under `/disks/` is rejected.
        fake.insert(
            "/1.0/storage-pools/wrong-name",
            json!({
                "name": "wrong-name",
                "driver": "btrfs",
                "config": {
                    "source": "/var/lib/incus/disks/other-pool.img",
                    "size": "5GiB",
                }
            }),
        );
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "wrong-name",
            10 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(0),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.pool_not_file_backed");
        assert!(fake.calls().iter().all(|c| c.method == "GET"));
    }

    #[test]
    fn rejects_shrink_same_size_and_sparse_overcommit_insufficient_host_space() {
        let fake = Fake::new();
        seed_file_backed_btrfs(&fake, "orbit-releases", 5, 512 * 1024 * 1024);

        // Same size rejected.
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "orbit-releases",
            5 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(GIB),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.pool_shrink_unsupported");

        // Smaller size rejected.
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "orbit-releases",
            2 * GIB,
            |_| Ok(20 * GIB),
            |_| Ok(GIB),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.pool_shrink_unsupported");

        // Sparse-file overcommit: 5 GiB pool with only 1 GiB actually allocated on disk, expanding
        // to 10 GiB needs (10 - 1) GiB + 512 MiB = 9.5 GiB free. 6 GiB free (which would pass a
        // naive `target - configured` check) MUST be rejected before any PATCH.
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "orbit-releases",
            10 * GIB,
            |_| Ok(6 * GIB),
            |_| Ok(GIB),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.insufficient_host_space");

        // One byte short of 9 GiB + 512 MiB buffer is also rejected.
        let err = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "orbit-releases",
            10 * GIB,
            |_| Ok(9 * GIB + HOST_FS_SAFETY_BUFFER_BYTES - 1),
            |_| Ok(GIB),
        )
        .unwrap_err();
        assert_eq!(err.code(), "storage.insufficient_host_space");
        assert!(fake.calls().iter().all(|c| c.method == "GET"));

        // Exactly 9 GiB + 512 MiB free succeeds.
        let expanded = expand_btrfs_pool_with(
            Some(&fake.socket()),
            "orbit-releases",
            10 * GIB,
            |_| Ok(9 * GIB + HOST_FS_SAFETY_BUFFER_BYTES),
            |_| Ok(GIB),
        )
        .expect("exact required space succeeds");
        assert_eq!(expanded.new_size_bytes, 10 * GIB);
    }

    #[test]
    fn file_allocated_bytes_distinguishes_sparse_holes_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.img");
        assert_eq!(file_allocated_bytes(&missing), Ok(0));

        let sparse = dir.path().join("sparse.img");
        let file = std::fs::File::create(&sparse).unwrap();
        file.set_len(16 * 1024 * 1024).unwrap();
        drop(file);
        assert_eq!(file_allocated_bytes(&sparse), Ok(0));

        std::fs::write(&sparse, vec![0xAB_u8; 64 * 1024]).unwrap();
        let allocated = file_allocated_bytes(&sparse).unwrap();
        assert!(
            allocated > 0,
            "expected nonzero allocated blocks after writing sparse file, got {allocated}"
        );
    }

    #[test]
    fn sync_release_pool_size_setting_keeps_applied_app_prod_in_sync() {
        let mut base = roles::tests::settings("orbit");
        base.state = std::env::temp_dir()
            .join(format!("orbit-pool-expand-sync-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        let initial = orbit_proto::RoleSettings::default();
        base.save_role_settings(&initial).unwrap();
        let effective = base.effective();
        let old_digest = roles::check::plan_digest(&roles::install("app-prod", &effective));
        role::record_applied(&effective, "app-prod", &old_digest).unwrap();

        sync_release_pool_size_setting(&base, &effective, 10 * GIB).unwrap();

        let reloaded = base.effective();
        assert_eq!(reloaded.release_pool_size, Some(10 * GIB));
        let expected_digest = roles::check::plan_digest(&roles::install("app-prod", &reloaded));
        assert_eq!(
            role::applied(&reloaded, "app-prod").as_deref(),
            Some(expected_digest.as_str())
        );
        std::fs::remove_dir_all(&base.state).unwrap();
    }
}
