//! `instance.transfer_export`, `instance.transfer_import` and `instance.transfer_restore`: move a development
//! Instance's container from one app-dev node to another.
//!
//! Orbit moved a host checkout: Swamp packed it on the source, copied the archive to its own node and on to the
//! destination over pinned SSH, bound to its SHA-256 and size, and unpacked it there; container Instances were refused.
//! Orbit's Instances are containers, so the archive is the container's Incus export, and NATS carries it in place of
//! Swamp: the source agent writes it into its own out-bucket (`bucket`, publish only), the Gateway checks it and copies
//! it into the destination's in-bucket, and the destination agent reads it back through the Gateway's object relay,
//! checks the same SHA-256 and size, and imports it ([`orbit_proto::object`]). The bytes never enter an action's
//! answer. The agent makes no bucket and reads none itself.
//!
//! The Gateway runs the flow: export on the source (the container stops; downtime starts), import on the destination,
//! `instance.start` there (units with the destination's values), the Route moved to the destination, then
//! `instance.destroy` on the source. A failure before the Route moved runs `instance.transfer_restore` on the source.
//!
//! An import that the agent's restart cut off runs again under the same order. It finds the container its first run
//! made, discards it and imports the archive again ([`clear_destination`]); the archive stays in the in-bucket until
//! the import answers. A finished import writes its receipt ([`import_receipt`]) before it lets go of its claim, so an
//! order that comes back after the import finished, but before the journal stored its answer, answers the same
//! container and address again instead of refusing the container as another's.

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    AGENT_UID, Context, WORKSPACE, address, container_name, incus, parse, power_discard, project,
    settings,
};

/// The largest export a transfer moves, as Orbit's archive relay allowed.
const BYTE_LIMIT: u64 = 16 << 30;
/// The longest an export, upload, download or import may take.
const MOVE_SECONDS: u64 = 3600;

#[derive(Debug, Deserialize)]
struct ExportParams {
    instance_id: u64,
    transfer: String,
    /// This node's out-bucket, which the Gateway made.
    bucket: String,
}

#[derive(Debug, Deserialize)]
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

/// `<state>/transfers/instance-<id>.import`: the transfer whose import is making this Instance's container on this
/// node. It is written before the import makes anything, so a second run of the same transfer knows the container it
/// finds as its own. It goes when the import ends: a finished import's container is the Instance's, and no later run
/// may discard it.
fn import_claim(ctx: &Context, instance_id: u64) -> Result<PathBuf, String> {
    let dir = Path::new(&ctx.roles.state).join("transfers");
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir.join(format!("instance-{instance_id}.import")))
}

/// `<state>/transfers/instance-<id>.imported`: the answer of the last import that finished making this Instance's
/// container on this node, with the transfer that made it.
fn import_receipt(ctx: &Context, instance_id: u64) -> Result<PathBuf, String> {
    let dir = Path::new(&ctx.roles.state).join("transfers");
    fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    Ok(dir.join(format!("instance-{instance_id}.imported")))
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, Deserialize)]
struct Receipt {
    transfer: String,
    container: String,
    address: String,
}

/// Writes the finished import's receipt, replaced in one rename and synced, before the claim goes.
fn write_receipt(path: &Path, receipt: &Receipt) -> Result<(), String> {
    let body = serde_json::to_vec(receipt).map_err(|e| e.to_string())?;
    orbit_atomic_file::Publish::new(0o600)
        .write(path, &body)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// The answer an earlier run of this same transfer gave, while its container still exists; none otherwise. A receipt
/// of another transfer is stale and goes.
fn earlier_import(
    path: &Path,
    transfer: &str,
    exists: impl FnOnce(&str) -> Result<bool, String>,
) -> Result<Option<Value>, String> {
    let Some(receipt) = fs::read(path)
        .ok()
        .and_then(|body| serde_json::from_slice::<Receipt>(&body).ok())
    else {
        return Ok(None);
    };
    if receipt.transfer != transfer {
        let _ = fs::remove_file(path);
        return Ok(None);
    }
    if !exists(&receipt.container)? {
        return Ok(None);
    }
    Ok(Some(
        json!({"container": receipt.container, "address": receipt.address}),
    ))
}

/// Removes any transfer import claim or receipt files for `instance_id` when its container is destroyed.
pub(super) fn forget_import_state(state: &str, instance_id: u64) {
    let dir = Path::new(state).join("transfers");
    let _ = fs::remove_file(dir.join(format!("instance-{instance_id}.import")));
    let _ = fs::remove_file(dir.join(format!("instance-{instance_id}.imported")));
}

/// Removes the seed archives an agent that stopped mid-download left in `<state>/transfers`. Runs at startup, before the
/// agent takes orders, so no download is in progress.
pub fn sweep_seed_archives(state: &str) {
    let dir = Path::new(state).join("transfers");
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("seed-") && name.ends_with(".tar.zst") {
            match fs::remove_file(entry.path()) {
                Ok(()) => tracing::info!(file = %name, "removed a stale seed archive"),
                Err(e) => tracing::warn!(file = %name, error = %e, "remove a stale seed archive"),
            }
        }
    }
}

/// The transfer a claim names; none when no import claimed the Instance.
fn claimed_by(claim: &Path) -> Option<String> {
    fs::read_to_string(claim).ok()
}

/// Names `transfer` in the claim, replaced in one rename and synced: it must outlive the agent that wrote it.
fn write_claim(claim: &Path, transfer: &str) -> Result<(), String> {
    orbit_atomic_file::Publish::new(0o600)
        .write(claim, transfer.as_bytes())
        .map_err(|e| format!("write {}: {e}", claim.display()))
}

/// Clears the destination for an import. A container under this transfer's own claim is what an earlier run of the
/// same order left when the agent stopped during the import: it goes, and the import starts over. Any other container
/// is not this transfer's, and the import refuses it.
fn clear_destination(
    name: &str,
    exists: bool,
    claimed_by: Option<&str>,
    transfer: &str,
    discard: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if !exists {
        return Ok(());
    }
    if claimed_by != Some(transfer) {
        return Err(format!(
            "instance.transfer_destination_exists: container {name} already exists"
        ));
    }
    tracing::info!(
        container = name,
        transfer,
        "discarding the container of an interrupted import"
    );
    discard()
}

/// Removes a container an import made.
fn discard_container(project: &str, name: &str) -> Result<(), String> {
    orbit_incus::instance_ensure(&orbit_incus::InstanceRequest {
        project: project.to_string(),
        name: name.to_string(),
        timeout_seconds: 120,
        state: orbit_incus::InstanceState::Absent,
        force: true,
        ..orbit_incus::InstanceRequest::default()
    })
    .map(drop)
    .map_err(incus::incus_error)
}

fn create_archive(path: &Path) -> Result<File, String> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))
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
    if p.bucket != orbit_proto::object::out_bucket(&ctx.subject_prefix, &ctx.node) {
        return Err("params.bucket is not this node's out-bucket".into());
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
        || incus::ensure(&project, &name, 120, orbit_incus::InstanceState::Stopped).map(|_| ()),
        || incus::unpin_address(None, &project, &name),
    )?;
    power_discard(ctx, p.instance_id)?;
    let file = archive(ctx, &p.transfer)?;
    let _ = fs::remove_file(&file);
    let result = (|| {
        orbit_incus::Local::default()
            .export_instance_zstd(&project, &name, &mut create_archive(&file)?, deadline())
            .map_err(incus::incus_error)?;
        let (sha256, bytes) = digest(&file)?;
        if bytes > BYTE_LIMIT {
            return Err(format!(
                "instance.transfer_too_large: the export holds {bytes} bytes"
            ));
        }
        nats.runtime.block_on(async {
            let mut reader = tokio::fs::File::open(&file)
                .await
                .map_err(|e| format!("open export: {e}"))?;
            let js = async_nats::jetstream::new(nats.client.clone());
            orbit_proto::object::write(&js, &p.bucket, &p.transfer, &mut reader, BYTE_LIMIT)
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
    let claim = import_claim(ctx, p.instance_id)?;
    let receipt = import_receipt(ctx, p.instance_id)?;
    // This transfer's import already finished: the order came back before the journal stored its answer.
    if let Some(answer) = earlier_import(&receipt, &p.transfer, |container| {
        incus::exists(&project, container)
    })? {
        let _ = fs::remove_file(&claim);
        return Ok(answer);
    }
    clear_destination(
        &name,
        incus::exists(&project, &name)?,
        claimed_by(&claim).as_deref(),
        &p.transfer,
        || discard_container(&project, &name),
    )?;
    write_claim(&claim, &p.transfer)?;
    let file = archive(ctx, &p.transfer)?;
    let _ = fs::remove_file(&file);
    let pool = super::super::roles::instances::pool(&ctx.roles, super::FLAVOR);
    let result = (|| {
        let (sha256, bytes) =
            nats.runtime
                .block_on(receive(ctx, &nats.client, &p.transfer, &file, p.bytes))?;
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
            let backup = File::open(&file).map_err(|error| error.to_string())?;
            orbit_incus::NodeSystem::new(orbit_incus::DEFAULT_SOCKET, deadline())
                .import_backup(
                    &orbit_incus::BackupTarget {
                        project: &project,
                        name: &name,
                        pool: &pool,
                    },
                    &backup,
                )
                .map_err(incus::incus_error)
        });
        // The container names the source node's bridge gateway and Mailpit port: it gets this node's before the first
        // start, so it boots with them. Keep Conn reachable from this agent for HTTP revokes before exposing it
        // on WireGuard. Then the container reserves the address this node's bridge gives it.
        let started = imported
            .and_then(|()| super::rebind::rewrite(ctx, &project, &name, p.web.as_ref()))
            .and_then(|()| match &p.conn {
                Some(conn) => {
                    super::conn::migrate_stopped_unit(&ctx.roles.effective(), &project, &name)?;
                    super::conn::publish(
                        &project,
                        &name,
                        &super::conn::Conn {
                            listen: Ipv4Addr::LOCALHOST,
                            ..conn.clone()
                        },
                    )
                }
                None => Ok(()),
            })
            .and_then(|()| super::power::ensure_awake(ctx, p.instance_id, None))
            .and_then(|()| address(&project, &name))
            .and_then(|a| super::pin_address(&project, &name, &a).map(|()| a));
        // The receipt is written before the claim goes: from then on a redelivered order answers the container it
        // made instead of refusing it.
        let started = started.and_then(|address| {
            write_receipt(
                &receipt,
                &Receipt {
                    transfer: p.transfer.clone(),
                    container: name.clone(),
                    address: address.clone(),
                },
            )
            .map(|()| address)
        });
        match started {
            Ok(address) => Ok(json!({"container": name, "address": address})),
            Err(e) => {
                // What this import made goes, whichever step failed: the container (none existed before) and the
                // Instance's ACL. The export stays in the in-bucket for a retry.
                let _ = discard_container(&project, &name);
                let _ = orbit_incus::acl_ensure(&orbit_incus::AclRequest {
                    project: "default".into(),
                    name: super::super::roles::access::instance_acl(&ctx.roles, p.instance_id),
                    state: orbit_incus::State::Absent,
                    timeout_ms: 60_000,
                    ..orbit_incus::AclRequest::default()
                });
                Err(e)
            }
        }
    })();
    let _ = fs::remove_file(&file);
    // The claim stays only while this import may have left a container behind.
    if result.is_ok() || matches!(incus::exists(&project, &name), Ok(false)) {
        let _ = fs::remove_file(&claim);
    }
    result
}

#[derive(Debug, Deserialize)]
struct PublishConnParams {
    instance_id: u64,
    conn: super::conn::Conn,
}

/// Moves the imported Conn proxy from loopback to its public address after the session revokes.
pub fn transfer_publish_conn(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: PublishConnParams = parse(params)?;
    p.conn.check()?;
    super::conn::publish(
        &project(&ctx.roles),
        &container_name(p.instance_id),
        &p.conn,
    )?;
    Ok(json!({}))
}

#[derive(Debug, Deserialize)]
struct RestoreParams {
    instance_id: u64,
    transfer: String,
    /// The address the Gateway records for the source container. The export dropped its reservation; a boot reserves it
    /// again and refuses (`instance.address_changed`) when the container comes up with another.
    address: String,
}

/// What the restore does with the Instance's sites: it leaves them for the Gateway's rollback wake.
const RESTORE_VISITORS: super::power::Visitors = super::power::Visitors::Hold;

/// Params [`RestoreParams`]. Wakes or starts the exported source container again through the power path, at its
/// recorded address and with its sites left as they are, and drops the export. Answers `{container, address}`.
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
    // The power path wakes a Frozen container (a failure before the export stopped it) and boots a Stopped one. It
    // leaves the sites: the Gateway's rollback wake renders the stale units before it releases visitors.
    super::power::awake(ctx, p.instance_id, Some(&p.address), RESTORE_VISITORS)?;
    let address = address(&project, &name)?;
    Ok(json!({"container": name, "address": address}))
}

/// A seed archive: the export of a container that becomes a Project's default, read through the Gateway's object relay
/// from this node's in-bucket, where the Gateway copied it.
#[derive(Debug, Deserialize)]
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

/// Receives the archive into a private file and checks its byte count and hash before passing it to Incus.
pub(super) fn import_seed_archive(
    ctx: &Context,
    project: &str,
    name: &str,
    seed: &SeedArchive,
) -> Result<&'static str, String> {
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let file = archive(ctx, &format!("seed-{}", uuid::Uuid::new_v4()))?;
    let pool = super::super::roles::instances::pool(&ctx.roles, super::FLAVOR);
    let received = nats.runtime.block_on(async {
        tokio::time::timeout(
            std::time::Duration::from_secs(MOVE_SECONDS),
            receive(ctx, &nats.client, &seed.name, &file, seed.bytes),
        )
        .await
        .map_err(|_| "instance.seed_archive_receive_timeout: download exceeded its deadline")?
    });
    let imported = received.and_then(|received| {
        import_verified_seed(
            &orbit_incus::NodeSystem::new(orbit_incus::DEFAULT_SOCKET, deadline()),
            &orbit_incus::BackupTarget {
                project,
                name,
                pool: &pool,
            },
            &file,
            seed,
            &received,
        )
    });
    let _ = fs::remove_file(&file);
    imported.map(|()| "archive")
}

fn import_verified_seed(
    incus: &orbit_incus::NodeSystem,
    target: &orbit_incus::BackupTarget<'_>,
    path: &Path,
    seed: &SeedArchive,
    received: &(String, u64),
) -> Result<(), String> {
    if received.0 != seed.sha256 || received.1 != seed.bytes {
        return Err(
            "instance.seed_archive_mismatch: the received archive is not the one uploaded".into(),
        );
    }
    let file = File::open(path).map_err(|e| format!("open the received seed archive: {e}"))?;
    incus
        .import_backup(target, &file)
        .map_err(|e| format!("instance.seed_archive_import_failed: {}", e.code))
}

fn deadline() -> std::time::Instant {
    std::time::Instant::now() + std::time::Duration::from_secs(MOVE_SECONDS)
}

/// Rebind a restored default to its node. Keep the archived workspace and clear source-managed files.
pub(super) fn prepare_seed(
    ctx: &Context,
    project: &str,
    name: &str,
    seed: &SeedArchive,
) -> Result<(), String> {
    let checkout_mark = format!("/var/lib/{}/workspace-checkout", ctx.roles.prefix);
    // The shared ini can also hold application settings. The create path removes only Orbit's stale prepend.
    let source_files = [checkout_mark.as_str()];
    let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let local = orbit_incus::NodeSystem::new(orbit_incus::DEFAULT_SOCKET, until);
    if let Err(error) = local.prepare_seed(project, name, &seed.sha256, settings(), &source_files) {
        if error.code == "instance.seed_archive_shape" {
            let _ = incus::ensure(project, name, 120, orbit_incus::InstanceState::Absent);
        }
        return Err(incus::incus_error(error));
    }
    Ok(())
}

/// Gives the checkout account ownership of workspace files created by the source web account.
/// The application group keeps its existing access. Run in the restored guest after Incus maps its IDs.
pub(super) fn own_seed_workspace(
    run: impl FnOnce(&[&str]) -> Result<String, String>,
) -> Result<(), String> {
    const WWW_DATA_UID: u32 = 33;
    let from = format!("--from=+{WWW_DATA_UID}");
    let owner = format!("+{AGENT_UID}");
    run(&[
        "/usr/bin/chown",
        "--recursive",
        "-P",
        "--no-dereference",
        &from,
        "--",
        &owner,
        WORKSPACE,
    ])
    .map(drop)
    .map_err(|error| format!("adopted workspace ownership: {error}"))
}

/// Reads object `transfer` from this node's in-bucket through the Gateway's object relay into `file`, at most `limit`
/// bytes, and returns its SHA-256 and size.
async fn receive(
    ctx: &Context,
    client: &async_nats::Client,
    transfer: &str,
    file: &Path,
    limit: u64,
) -> Result<(String, u64), String> {
    let mut object =
        orbit_proto::object::Reader::new(client.clone(), &ctx.subject_prefix, &ctx.node, transfer);
    let mut out = create_archive(file)?;
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    while let Some(chunk) = object
        .next()
        .await
        .map_err(|e| format!("instance.transfer_receive_failed: {e}"))?
    {
        bytes += chunk.len() as u64;
        if bytes > limit {
            return Err(
                "instance.transfer_archive_mismatch: the export is longer than sent".into(),
            );
        }
        hash.update(&chunk);
        out.write_all(&chunk)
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
    fn adopted_workspace_changes_only_the_source_web_uid_without_following_links() {
        own_seed_workspace(|argv| {
            assert_eq!(
                argv,
                [
                    "/usr/bin/chown",
                    "--recursive",
                    "-P",
                    "--no-dereference",
                    "--from=+33",
                    "--",
                    "+2750",
                    "/srv/workspace"
                ]
            );
            Ok(String::new())
        })
        .expect("normalize the workspace in the restored container");
    }

    /// A rollback's restore leaves the Instance's sites, so no visit is released to the source's stale Process units
    /// before the Gateway's rollback wake renders them.
    #[test]
    fn the_restore_leaves_the_sites_to_the_rollback_wake() {
        assert_eq!(RESTORE_VISITORS, super::super::power::Visitors::Hold);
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

    /// An agent restart cuts an import off after Incus made the container. The same order runs again: it discards
    /// that container and imports again. A container no import of this transfer made is refused untouched.
    #[test]
    fn a_rerun_import_discards_only_its_own_interrupted_container() {
        let dir = tempfile::tempdir().unwrap();
        let claim = dir.path().join("instance-3.import");
        let discarded = std::cell::Cell::new(0);
        let clear = |exists: bool, transfer: &str| {
            clear_destination(
                "instance-3",
                exists,
                claimed_by(&claim).as_deref(),
                transfer,
                || {
                    discarded.set(discarded.get() + 1);
                    Ok(())
                },
            )
        };

        // No import claimed the Instance: its container is someone else's.
        assert!(claimed_by(&claim).is_none());
        let err = clear(true, "operation-1").unwrap_err();
        assert!(
            err.starts_with("instance.transfer_destination_exists"),
            "{err}"
        );
        clear(false, "operation-1").unwrap();
        assert_eq!(discarded.get(), 0);

        // The first run claims the Instance, makes the container and stops. The rerun discards it.
        write_claim(&claim, "operation-1").unwrap();
        clear(true, "operation-1").unwrap();
        assert_eq!(discarded.get(), 1);

        // Another transfer finds the container of the first: refused, and left as it is.
        let err = clear(true, "operation-2").unwrap_err();
        assert!(
            err.starts_with("instance.transfer_destination_exists"),
            "{err}"
        );
        assert_eq!(discarded.get(), 1);

        // A later import of the Instance takes the claim over.
        write_claim(&claim, "operation-2").unwrap();
        assert_eq!(claimed_by(&claim).as_deref(), Some("operation-2"));
        assert!(!claim.with_extension("import.tmp").exists());

        // A container that cannot be discarded fails the import before anything is received.
        let err = clear_destination(
            "instance-3",
            true,
            Some("operation-2"),
            "operation-2",
            || Err("incus.instance_delete_failed".into()),
        )
        .unwrap_err();
        assert_eq!(err, "incus.instance_delete_failed");
    }

    #[test]
    fn a_finished_import_answers_its_redelivered_order_from_its_receipt() {
        let dir = std::env::temp_dir().join(format!("orbit-receipt-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("instance-7.imported");
        let receipt = Receipt {
            transfer: "operation-1".into(),
            container: "instance-7".into(),
            address: "10.253.1.20".into(),
        };

        // No receipt: the import runs.
        assert_eq!(earlier_import(&path, "operation-1", |_| Ok(true)), Ok(None));

        write_receipt(&path, &receipt).unwrap();
        // The same transfer gets the saved container and address while the container exists.
        assert_eq!(
            earlier_import(&path, "operation-1", |c| Ok(c == "instance-7")),
            Ok(Some(
                json!({"container": "instance-7", "address": "10.253.1.20"})
            ))
        );
        // A container that went is not answered.
        assert_eq!(
            earlier_import(&path, "operation-1", |_| Ok(false)),
            Ok(None)
        );
        assert!(path.exists());
        // Another transfer's receipt is stale and goes.
        assert_eq!(earlier_import(&path, "operation-2", |_| Ok(true)), Ok(None));
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_sweeps_only_stale_seed_archives() {
        let state = std::env::temp_dir().join(format!("orbit-sweep-{}", uuid::Uuid::new_v4()));
        let dir = state.join("transfers");
        fs::create_dir_all(&dir).unwrap();
        for name in [
            "seed-0b7c.tar.zst",
            "operation-1.tar.zst",
            "instance-7.import",
            "instance-7.imported",
            "seed-notes.txt",
        ] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        sweep_seed_archives(state.to_str().unwrap());
        let mut left: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                "instance-7.import",
                "instance-7.imported",
                "operation-1.tar.zst",
                "seed-notes.txt"
            ]
        );
        // A state folder without transfers is fine.
        sweep_seed_archives(state.join("missing").to_str().unwrap());
        let _ = fs::remove_dir_all(&state);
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
    fn a_bad_seed_is_refused_by_typed_import_and_a_digest_mismatch_never_reaches_incus() {
        use std::{
            io::{BufRead as _, BufReader},
            os::unix::net::UnixListener,
        };

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("incus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let path = dir.path().join("archive");
        let contents = b"invalid backup bytes";
        fs::write(&path, contents).unwrap();
        let seed = SeedArchive {
            name: "test-archive".into(),
            sha256: format!("{:x}", Sha256::digest(contents)),
            bytes: contents.len() as u64,
        };
        let incus = orbit_incus::NodeSystem::new(
            &socket,
            std::time::Instant::now() + std::time::Duration::from_secs(3),
        );
        let target = orbit_incus::BackupTarget {
            project: "orbit",
            name: "instance-19",
            pool: "local",
        };
        let error =
            import_verified_seed(&incus, &target, &path, &seed, &("0".repeat(64), seed.bytes))
                .unwrap_err();
        assert!(
            error.starts_with("instance.seed_archive_mismatch"),
            "{error}"
        );

        let reply = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut client);
            let mut headers = Vec::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                headers.push(line);
            }
            assert_eq!(headers[0], "POST /1.0/instances?project=orbit HTTP/1.0\r\n");
            assert!(
                headers.contains(&"X-Incus-pool: local\r\n".into()),
                "{headers:?}"
            );
            assert!(
                headers.contains(&"X-Incus-name: instance-19\r\n".into()),
                "{headers:?}"
            );
            let mut body = vec![0; contents.len()];
            reader.read_exact(&mut body).unwrap();
            assert_eq!(body, contents);
            client.write_all(
                b"HTTP/1.0 400 Bad Request\r\n\r\n{\"type\":\"error\",\"error_code\":400,\"error\":\"malformed\"}",
            ).unwrap();
        });
        let error = import_verified_seed(
            &incus,
            &target,
            &path,
            &seed,
            &(seed.sha256.clone(), seed.bytes),
        )
        .unwrap_err();
        assert!(
            error.starts_with("instance.seed_archive_import_failed:"),
            "{error}"
        );
        reply.join().unwrap();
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
