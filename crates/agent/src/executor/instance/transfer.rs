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

use super::{
    Context, address, container_name, incus, parse, power_discard, project, run, start_container,
};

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
    let instance = incus::query(&incus::instance_path(&project, &name))?
        .ok_or_else(|| format!("container {name} not found"))?;
    // A sleeping container is woken by the stop; its power state and asleep marker go with the stop.
    if instance["status"] != "Stopped" {
        if instance["status"] == "Frozen" {
            run(60, &["incus", "start", "--project", &project, &name], None)?;
        }
        run(
            120,
            &[
                "incus",
                "stop",
                "--project",
                &project,
                "--timeout",
                "60",
                &name,
            ],
            None,
        )?;
    }
    power_discard(ctx, p.instance_id)?;
    let file = archive(ctx, &p.transfer)?;
    let _ = fs::remove_file(&file);
    let file_arg = file.to_string_lossy().into_owned();
    let result = (|| {
        run(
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
            None,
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
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let project = project(&ctx.roles);
    let name = container_name(p.instance_id);
    if incus::query(&incus::instance_path(&project, &name))?.is_some() {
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
        run(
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
            None,
        )?;
        let started = start_container(&project, &name).and_then(|()| address(&project, &name));
        match started {
            Ok(address) => Ok(json!({"container": name, "address": address})),
            Err(e) => {
                // Only the container this import made goes; the export stays in the bucket for a retry.
                let _ = run(
                    120,
                    &["incus", "delete", "--force", "--project", &project, &name],
                    None,
                );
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

/// Params `{instance_id, transfer}`. Starts the exported source container again and drops the export. Answers
/// `{container, address}`.
pub fn transfer_restore(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: ExportParams = parse(params)?;
    if !valid_transfer(&p.transfer) {
        return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
    }
    let project = project(&ctx.roles);
    let name = container_name(p.instance_id);
    let instance = incus::query(&incus::instance_path(&project, &name))?
        .ok_or_else(|| format!("container {name} not found"))?;
    if instance["status"] != "Running" {
        start_container(&project, &name)?;
    }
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
    }
}
