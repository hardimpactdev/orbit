//! `instance.transfer_export`, `instance.transfer_import` and `instance.transfer_restore`: move a development
//! Instance's container from one app-dev node to another.
//!
//! Orbit moved a host checkout: Swamp packed it on the source, copied the archive to its own node and on to the
//! destination over pinned SSH, bound to its SHA-256 and size, and unpacked it there; container Instances were refused.
//! Omega's Instances are containers, so the archive is the container's Incus export, and NATS carries it in place of
//! Swamp: the source agent puts it into the JetStream object store bucket `<prefix>-transfers`, and the destination
//! agent reads it back, checks the same SHA-256 and size, and imports it. The bytes never enter an action's answer.
//!
//! The Gateway runs the flow: export on the source (the container stops; downtime starts), import on the destination,
//! `instance.start` there (units with the destination's values), the Route moved to the destination, then
//! `instance.destroy` on the source. A failure before the Route moved runs `instance.transfer_restore` on the source.

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_nats::jetstream::{self, object_store};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt as _;

use super::{Context, address, container_name, incus, parse, power_discard, project, settings};

/// The largest export a transfer moves, as Orbit's archive relay allowed.
const BYTE_LIMIT: u64 = 16 << 30;
/// An abandoned object leaves the bucket after a day.
const OBJECT_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
/// The longest an export, upload, download or import may take.
const MOVE_SECONDS: u64 = 3600;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportParams {
    instance_id: u64,
    transfer: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ImportParams {
    instance_id: u64,
    transfer: String,
    sha256: String,
    bytes: u64,
    /// Where the Instance's Conn Server is published on this node; the export's proxy names the source node.
    #[serde(default)]
    conn: Option<super::conn::Conn>,
    /// The Instance's web server, when it serves web pages: its FrankenPHP configuration is written for this node.
    web: Option<super::render::Web>,
}

/// A transfer's object name: 8 to 64 characters of letters, digits, `-` and `_` (an Operation id).
fn valid_transfer(t: &str) -> bool {
    (8..=64).contains(&t.len())
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `<state>/transfers/<transfer>.tar.zst`, the export's file on this node while it moves.
fn archive(ctx: &Context, transfer: &str) -> Result<PathBuf, String> {
    let dir = Path::new(&ctx.roles.state).join("transfers");
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir.join(format!("{transfer}.tar.zst")))
}

fn bucket(ctx: &Context) -> String {
    orbit_proto::subject::transfer_bucket(&ctx.subject_prefix)
}

/// The transfer bucket, made when it does not exist yet.
async fn store(
    client: &async_nats::Client,
    name: String,
) -> Result<object_store::ObjectStore, String> {
    let js = jetstream::new(client.clone());
    if let Ok(store) = js.get_object_store(&name).await {
        return Ok(store);
    }
    js.create_object_store(object_store::Config {
        bucket: name,
        description: Some("Orbit Instance transfers".into()),
        max_age: OBJECT_MAX_AGE,
        ..Default::default()
    })
    .await
    .map_err(|e| format!("transfer bucket: {e}"))
}

/// Brings the source container to Stopped for its export and drops the address its NIC reserves. A container that is
/// not stopped wakes through the power path first: a Frozen one is restored and unfrozen under the power lock, its swap
/// limits closed and its asleep marker removed, so nothing of its sleep goes into the export. Then it stops. The reserved
/// address belongs to this node's bridge, and Incus refuses to import a NIC that reserves an address outside the
/// destination's subnet or one in use there; `instance.transfer_restore` reserves it again when the source comes back.
fn ready_for_export(
    status: &str,
    wake: impl FnOnce() -> Result<(), String>,
    stop: impl FnOnce() -> Result<(), String>,
    unpin: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if status != "Stopped" {
        wake()?;
        stop()?;
    }
    unpin()
}

/// Params [`ExportParams`]. Answers `{transfer, sha256, bytes}`.
pub fn transfer_export(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: ExportParams = parse(params)?;
    if !valid_transfer(&p.transfer) {
        return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
    }
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let project = project(&ctx.roles);
    let name = container_name(p.instance_id);
    let instance =
        incus::instance(&project, &name)?.ok_or_else(|| format!("container {name} not found"))?;
    ready_for_export(
        &instance.status,
        || super::power::wake_headless(ctx, p.instance_id),
        || incus::ensure(&project, &name, 120, json!({"state": "stopped"})).map(|_| ()),
        || incus::unpin_address(None, &project, &name),
    )?;
    power_discard(ctx, p.instance_id)?;
    let file = archive(ctx, &p.transfer)?;
    let _ = fs::remove_file(&file);
    let file_arg = file.to_string_lossy().into_owned();
    let result = (|| {
        incus::command(
            MOVE_SECONDS,
            &[
                "incus",
                "export",
                "--project",
                &project,
                "--instance-only",
                "--compression",
                "zstd",
                &name,
                &file_arg,
            ],
        )?;
        let (sha256, bytes) = digest(&file)?;
        if bytes > BYTE_LIMIT {
            return Err(format!(
                "instance.transfer_too_large: the export holds {bytes} bytes"
            ));
        }
        nats.runtime.block_on(async {
            let store = store(&nats.client, bucket(ctx)).await?;
            let mut reader = tokio::fs::File::open(&file)
                .await
                .map_err(|e| format!("open export: {e}"))?;
            store
                .put(p.transfer.as_str(), &mut reader)
                .await
                .map_err(|e| format!("instance.transfer_send_failed: {e}"))
        })?;
        Ok(json!({"transfer": p.transfer, "sha256": sha256, "bytes": bytes}))
    })();
    let _ = fs::remove_file(&file);
    result
}

/// Params [`ImportParams`]. Answers `{container, address}`.
pub fn transfer_import(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: ImportParams = parse(params)?;
    if !valid_transfer(&p.transfer) {
        return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
    }
    if !valid_sha256(&p.sha256) {
        return Err("params.sha256 is 64 lowercase hexadecimal characters".into());
    }
    if p.bytes == 0 || p.bytes > BYTE_LIMIT {
        return Err(format!("params.bytes is 1 to {BYTE_LIMIT}"));
    }
    if let Some(conn) = &p.conn {
        conn.check()?;
    }
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let project = project(&ctx.roles);
    let name = container_name(p.instance_id);
    if incus::exists(&project, &name)? {
        return Err(format!(
            "instance.transfer_destination_exists: container {name} already exists"
        ));
    }
    let file = archive(ctx, &p.transfer)?;
    let file_arg = file.to_string_lossy().into_owned();
    let pool = super::super::roles::instances::pool(&ctx.roles, super::FLAVOR);
    let result = (|| {
        let (sha256, bytes) = nats.runtime.block_on(receive(
            &nats.client,
            bucket(ctx),
            &p.transfer,
            &file,
            p.bytes,
        ))?;
        if sha256 != p.sha256 || bytes != p.bytes {
            return Err("instance.transfer_archive_mismatch: the received export is not the one that was sent".into());
        }
        // The Instance's own ACL exists on the destination before the import: the exported container's eth0 names it
        // (`16de962`), and `instance.connection_environment` fills its egress rules right after. The export reserves
        // no address (see [`ready_for_export`]), so Incus accepts its NIC on this node's bridge.
        let imported = super::attach::own_acl(
            &ctx.roles,
            p.instance_id,
            &std::collections::BTreeSet::new(),
        )
        .and_then(|_| {
            incus::command(
                MOVE_SECONDS,
                &[
                    "incus",
                    "import",
                    "--project",
                    &project,
                    "--storage",
                    &pool,
                    &file_arg,
                    &name,
                ],
            )
            .map(drop)
        });
        // The container names the source node's bridge gateway and Mailpit port: it gets this node's before the first
        // start, so it boots with them. The imported Conn proxy listens on the source node's address; it moves too.
        // Then the container reserves the address this node's bridge gives it.
        let started = imported
            .and_then(|()| super::rebind::rewrite(&ctx.roles, &project, &name, p.web.as_ref()))
            .and_then(|()| match &p.conn {
                Some(conn) => super::conn::publish(&project, &name, conn),
                None => Ok(()),
            })
            .and_then(|()| super::power::ensure_awake(ctx, p.instance_id, None))
            .and_then(|()| address(&project, &name))
            .and_then(|a| super::pin_address(&project, &name, &a).map(|()| a));
        match started {
            Ok(address) => Ok(json!({"container": name, "address": address})),
            Err(e) => {
                // What this import made goes, whichever step failed: the container (none existed before) and the
                // Instance's ACL. The export stays in the bucket for a retry.
                let _ = incus::ensure(
                    &project,
                    &name,
                    120,
                    json!({"state": "absent", "force": true}),
                );
                let _ = orbit_incus::acl_ensure(&json!({
                    "project": "default",
                    "name": super::super::roles::access::instance_acl(&ctx.roles, p.instance_id),
                    "state": "absent",
                    "timeout_ms": 60_000,
                }));
                Err(e)
            }
        }
    })();
    let _ = fs::remove_file(&file);
    if result.is_ok() {
        delete_object(ctx, &p.transfer);
    }
    result
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreParams {
    instance_id: u64,
    transfer: String,
    /// The address the Gateway records for the source container. The export dropped its reservation; a boot reserves it
    /// again and refuses (`instance.address_changed`) when the container comes up with another.
    address: String,
}

/// What the restore does with the asleep marker: it keeps it for the Gateway's rollback wake.
const RESTORE_MARKER: super::power::Marker = super::power::Marker::Hold;

/// Params [`RestoreParams`]. Wakes or starts the exported source container again through the power path, at its
/// recorded address and with the asleep marker kept, and drops the export. Answers `{container, address}`.
pub fn transfer_restore(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: RestoreParams = parse(params)?;
    if !valid_transfer(&p.transfer) {
        return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
    }
    let project = project(&ctx.roles);
    let name = container_name(p.instance_id);
    if !incus::exists(&project, &name)? {
        return Err(format!("container {name} not found"));
    }
    // The power path wakes a Frozen container (a failure before the export stopped it) and boots a Stopped one. It keeps
    // the asleep marker: the Gateway's rollback wake renders the stale units before it releases visitors.
    super::power::awake(ctx, p.instance_id, Some(&p.address), RESTORE_MARKER)?;
    let address = address(&project, &name)?;
    if let Some(nats) = &ctx.nats {
        let _ = nats.runtime.block_on(async {
            store(&nats.client, bucket(ctx))
                .await?
                .delete(&p.transfer)
                .await
                .map_err(|e| e.to_string())
        });
    }
    Ok(json!({"container": name, "address": address}))
}

/// A seed archive: the export of a container that becomes a Project's default, read from the transfer bucket.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SeedArchive {
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
}

impl SeedArchive {
    pub(super) fn check(&self) -> Result<(), String> {
        if !valid_transfer(&self.name) {
            return Err("params.seed_archive.name is 8 to 64 letters, digits, - or _".into());
        }
        if !valid_sha256(&self.sha256) {
            return Err("params.seed_archive.sha256 is 64 lowercase hexadecimal characters".into());
        }
        if self.bytes == 0 || self.bytes > BYTE_LIMIT {
            return Err(format!("params.seed_archive.bytes is 1 to {BYTE_LIMIT}"));
        }
        Ok(())
    }
}

/// The local devices a seed archive may carry: its root disk only. The project's profile gives the network and the
/// runtime, so the container gets this node's.
pub(super) fn foreign_devices(devices: &serde_json::Map<String, Value>) -> Vec<String> {
    devices
        .iter()
        .filter(|(name, d)| !(name.as_str() == "root" && d["type"] == "disk" && d["path"] == "/"))
        .map(|(name, _)| name.clone())
        .collect()
}

/// Makes the stopped container `name` from a seed archive: receives it, checks its SHA-256 and size, imports it into
/// the Instance pool, refuses one that carries a device other than its root disk, and gives it the project's profile,
/// [`settings`] and a new ID map. The workspace mark of the old Instance goes, so the create checks out on its own.
/// The archive leaves the bucket once imported.
pub(super) fn import_seed_archive(
    ctx: &Context,
    project: &str,
    name: &str,
    archive: &SeedArchive,
) -> Result<&'static str, String> {
    archive.check()?;
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let file = self::archive(ctx, &archive.name)?;
    let file_arg = file.to_string_lossy().into_owned();
    let pool = super::super::roles::instances::pool(&ctx.roles, super::FLAVOR);
    let received = nats.runtime.block_on(receive(
        &nats.client,
        bucket(ctx),
        &archive.name,
        &file,
        archive.bytes,
    ));
    let imported = received.and_then(|(sha256, bytes)| {
        if sha256 != archive.sha256 || bytes != archive.bytes {
            return Err("instance.seed_archive_mismatch: the received archive is not the one that was uploaded".into());
        }
        incus::command(
            MOVE_SECONDS,
            &["incus", "import", "--project", project, "--storage", &pool, &file_arg, name],
        )
        .map(drop)
    });
    let _ = fs::remove_file(&file);
    imported?;
    if let Err(e) = shape_seed(ctx, project, name) {
        let _ = incus::ensure(
            project,
            name,
            120,
            json!({"state": "absent", "force": true}),
        );
        return Err(e);
    }
    delete_object(ctx, &archive.name);
    Ok("archive")
}

fn shape_seed(ctx: &Context, project: &str, name: &str) -> Result<(), String> {
    let url = format!("/1.0/instances/{name}?project={project}");
    let read: Value = serde_json::from_str(&incus::command(60, &["incus", "query", &url])?)
        .map_err(|e| format!("read the imported container: {e}"))?;
    let foreign = read["devices"]
        .as_object()
        .map(foreign_devices)
        .unwrap_or_default();
    if !foreign.is_empty() {
        return Err(format!(
            "instance.seed_archive_shape: the archive carries the devices {}; only its root disk may come",
            foreign.join(", ")
        ));
    }
    incus::command(
        60,
        &[
            "incus",
            "profile",
            "assign",
            "--project",
            project,
            name,
            "default",
        ],
    )?;
    // A new ID map from this node's free ranges on the first start.
    incus::command(
        60,
        &[
            "incus",
            "config",
            "unset",
            "--project",
            project,
            name,
            "volatile.idmap.base",
            "volatile.idmap.next",
        ],
    )?;
    let mut set = vec![
        "incus".to_owned(),
        "config".into(),
        "set".into(),
        "--project".into(),
        project.into(),
        name.into(),
    ];
    if let Some(keys) = settings().as_object() {
        set.extend(
            keys.iter()
                .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or_default())),
        );
    }
    let argv: Vec<&str> = set.iter().map(String::as_str).collect();
    incus::command(60, &argv)?;
    incus::remove_file(
        project,
        name,
        &format!("/var/lib/{}/workspace-checkout", ctx.roles.prefix),
    )
}

fn delete_object(ctx: &Context, transfer: &str) {
    if let Some(nats) = &ctx.nats {
        let result = nats.runtime.block_on(async {
            store(&nats.client, bucket(ctx))
                .await?
                .delete(transfer)
                .await
                .map_err(|e| e.to_string())
        });
        if let Err(err) = result {
            tracing::warn!(%err, "transfer object delete failed; it expires in a day");
        }
    }
}

/// Reads object `transfer` into `file`, at most `limit` bytes, and returns its SHA-256 and size.
async fn receive(
    client: &async_nats::Client,
    bucket: String,
    transfer: &str,
    file: &Path,
    limit: u64,
) -> Result<(String, u64), String> {
    let store = store(client, bucket).await?;
    let mut object = store
        .get(transfer)
        .await
        .map_err(|e| format!("instance.transfer_receive_failed: {e}"))?;
    let mut out = File::create(file).map_err(|e| format!("create {}: {e}", file.display()))?;
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        let n = object
            .read(&mut buffer)
            .await
            .map_err(|e| format!("instance.transfer_receive_failed: {e}"))?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > limit {
            return Err(
                "instance.transfer_archive_mismatch: the export is longer than sent".into(),
            );
        }
        hash.update(&buffer[..n]);
        out.write_all(&buffer[..n])
            .map_err(|e| format!("write export: {e}"))?;
    }
    out.sync_all().map_err(|e| format!("write export: {e}"))?;
    Ok((hex(&hash.finalize()), bytes))
}

/// A file's SHA-256 and size.
fn digest(path: &Path) -> Result<(String, u64), String> {
    let mut file = File::open(path).map_err(|e| format!("open export: {e}"))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 256 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("read export: {e}"))?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        hash.update(&buffer[..n]);
    }
    Ok((hex(&hash.finalize()), bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rollback's restore keeps the asleep marker, so no visit reaches the source's stale Process units before the
    /// Gateway's rollback wake renders them and releases visitors.
    #[test]
    fn the_restore_keeps_the_asleep_marker() {
        assert_eq!(RESTORE_MARKER, super::super::power::Marker::Hold);
        assert_eq!(RESTORE_MARKER.probe(), orbit_power::WebProbe::Lifecycle);
    }

    /// A Frozen or Running source wakes through the power path before it stops; a Stopped one is left as it is; a
    /// failed wake stops nothing. Every export drops the NIC's reserved address last, so the destination's Incus
    /// accepts the NIC on its own bridge.
    #[test]
    fn the_export_wakes_a_sleeping_source_and_drops_its_reserved_address() {
        for (status, expected) in [
            ("Frozen", vec!["wake", "stop", "unpin"]),
            ("Running", vec!["wake", "stop", "unpin"]),
            ("Stopped", vec!["unpin"]),
        ] {
            let events = std::cell::RefCell::new(Vec::new());
            ready_for_export(
                status,
                || {
                    events.borrow_mut().push("wake");
                    Ok(())
                },
                || {
                    events.borrow_mut().push("stop");
                    Ok(())
                },
                || {
                    events.borrow_mut().push("unpin");
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(*events.borrow(), expected, "{status}");
        }
        let touched = std::cell::Cell::new(false);
        let err = ready_for_export(
            "Frozen",
            || Err("instance.container_frozen_unmanaged".into()),
            || {
                touched.set(true);
                Ok(())
            },
            || {
                touched.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(err, "instance.container_frozen_unmanaged");
        assert!(!touched.get());
    }

    /// A restore carries the recorded address: the export dropped its reservation.
    #[test]
    fn restore_params_require_the_recorded_address() {
        let p: RestoreParams =
            parse(&json!({"instance_id": 3, "transfer": "operation-1", "address": "10.253.0.30"}))
                .unwrap();
        assert_eq!(p.address, "10.253.0.30");
        assert!(
            parse::<RestoreParams>(&json!({"instance_id": 3, "transfer": "operation-1"})).is_err()
        );
    }

    #[test]
    fn transfer_names_and_digests_are_checked() {
        assert!(valid_transfer("0b9f3c1e-op-42"));
        assert!(!valid_transfer("short"));
        assert!(!valid_transfer("../../etc/passwd"));
        assert!(!valid_transfer(&"a".repeat(65)));
        assert!(valid_sha256(&"a".repeat(64)));
        assert!(!valid_sha256(&"A".repeat(64)));
    }

    #[test]
    fn digest_matches_sha256() {
        let path = std::env::temp_dir().join(format!("orbit-digest-{}", uuid::Uuid::new_v4()));
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            digest(&path).unwrap(),
            (
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
                3
            )
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_seed_archive_brings_only_its_root_disk() {
        let devices = |v: Value| foreign_devices(v.as_object().unwrap());
        assert!(
            devices(json!({"root": {"type": "disk", "path": "/", "pool": "p", "size": "40GiB"}}))
                .is_empty()
        );
        assert_eq!(
            devices(
                json!({"root": {"type": "disk", "path": "/"}, "eth0": {"type": "nic"},
                "orbit-runtime": {"type": "disk", "path": "/opt/orbit-runtime"}})
            ),
            vec!["eth0".to_owned(), "orbit-runtime".to_owned()]
        );
        assert_eq!(
            devices(json!({"root": {"type": "disk", "path": "/data"}})),
            vec!["root".to_owned()]
        );
    }

    #[test]
    fn a_seed_archive_is_checked_before_any_work() {
        let ok = SeedArchive {
            name: "seed-archive-0001".into(),
            sha256: "a".repeat(64),
            bytes: 1,
        };
        assert!(ok.check().is_ok());
        let bad = SeedArchive {
            name: "../x".into(),
            ..ok
        };
        assert!(
            bad.check()
                .unwrap_err()
                .starts_with("params.seed_archive.name")
        );
        let bad = SeedArchive {
            name: "seed-archive-0001".into(),
            sha256: "x".into(),
            bytes: 1,
        };
        assert!(
            bad.check()
                .unwrap_err()
                .starts_with("params.seed_archive.sha256")
        );
        let bad = SeedArchive {
            name: "seed-archive-0001".into(),
            sha256: "a".repeat(64),
            bytes: 0,
        };
        assert!(
            bad.check()
                .unwrap_err()
                .starts_with("params.seed_archive.bytes")
        );
    }

    #[test]
    fn import_refuses_bad_params_before_any_work() {
        let ctx = crate::executor::tests::ctx();
        let err = transfer_import(
            &ctx,
            &json!({"instance_id": 3, "transfer": "operation-1", "sha256": "x", "bytes": 1}),
        )
        .unwrap_err();
        assert_eq!(err, "params.sha256 is 64 lowercase hexadecimal characters");
        let err = transfer_import(
            &ctx,
            &json!({"instance_id": 3, "transfer": "operation-1", "sha256": "a".repeat(64), "bytes": 0}),
        )
        .unwrap_err();
        assert!(err.starts_with("params.bytes"), "{err}");
        // The Conn Server's place on this node is checked before any work too.
        let err = transfer_import(
            &ctx,
            &json!({"instance_id": 3, "transfer": "operation-1", "sha256": "a".repeat(64), "bytes": 1,
                "conn": {"listen": "10.44.0.11", "port": 80, "label": "x.shop", "title": "Shop"}}),
        )
        .unwrap_err();
        assert_eq!(err, "params.conn.port must be 1024 or higher");
    }
}
