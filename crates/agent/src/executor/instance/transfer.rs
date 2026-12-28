//! `instance.transfer_export`, `instance.transfer_import` and `instance.transfer_restore`: move a development
//! Instance's container from one app-dev node to another, or a single-node production Instance's live release, shared
//! volume and release state from one app-prod node to another (`"flavor": "production"`).
//!
//! Orbit moved a host checkout: Swamp packed it on the source, copied the archive to its own node and on to the
//! destination over pinned SSH, bound to its SHA-256 and size, and unpacked it there; container Instances were refused.
//! Orbit's Instances are containers, so the archive is the container's Incus export. The order names what carries it
//! ([`Carrier`]):
//!
//! - the bulk lane ([`orbit_agent::lane`]): the source agent stages it, immutable, the Hub signs a ticket for it, and
//!   `bulk.fetch` has the destination agent read it from the source. The staged export goes with `bulk.release`.
//! - NATS, when an end is not ready for the lane: the source agent writes it into its own out-bucket (`bucket`, publish
//!   only), the Hub checks it and copies it into the destination's in-bucket, and the destination agent reads it back
//!   through the Hub's object relay ([`orbit_proto::object`]). The agent makes no bucket and reads none itself.
//!
//! Either way the destination checks the same SHA-256 and size and imports it, and the bytes never enter an action's
//! answer.
//!
//! The Hub runs the flow: export on the source (the container stops; downtime starts), import on the destination,
//! `instance.start` there (units with the destination's values), the Route moved to the destination, then
//! `instance.destroy` on the source. A failure before the Route moved runs `instance.transfer_restore` on the source.
//!
//! An import that the agent's restart cut off runs again under the same order. It finds the container its first run
//! made, discards it and imports the archive again ([`clear_destination`]); the archive stays in the in-bucket, or as
//! `bulk.fetch` left it, until the import answers. A finished import writes its receipt ([`import_receipt`]) before it lets go of its claim, so an
//! order that comes back after the import finished, but before the journal stored its answer, answers the same
//! container and address again instead of refusing the container as another's.
//!
//! A production export is one tar of three parts, in this order: `manifest.json` (the live commit and the release's
//! record), `shared.tar.zst` (the Incus backup of `instance-<id>-shared`) and `release.tar.zst` (the Incus backup of the
//! live release container). The whole export is held to the same 16 GiB and checked by the same SHA-256 and size. The
//! release side (drain, import, readiness, restore) is [`super::release`]'s; the old release, preparation, its
//! snapshots and the bare mirror stay on the source. A failed production import removes the volume, containers and
//! folder it made; the claim and the receipt work as for a development import.
//!
//! A split web transfer (`"split_web": true`) moves the web release of a split production Instance. Its export has a
//! fourth part, `workspace.tar.zst` (the Incus backup of the live release's writable `workspace-<id>-<short sha>`
//! volume), between the shared volume and the release, under the same limit, digest, receipt and claim. Nothing is
//! rebuilt from Git. Without `split_web` the export and its parser stay the three parts above.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use orbit_agent::lane::Lane;
use orbit_bulk::staging::Stored;
use orbit_bulk::{Error, code};
use orbit_proto::ActionError;
use orbit_proto::bulk::{Carrier, SignedTicket};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{
    AGENT_UID, Context, WORKSPACE, address, container_name, incus, parse, power_discard,
    production, project, release, settings,
};

/// The largest export a transfer moves, as Orbit's archive relay allowed.
const BYTE_LIMIT: u64 = 16 << 30;
/// The longest an export, upload, download or import may take.
const MOVE_SECONDS: u64 = 3600;

#[derive(Debug, Deserialize)]
struct ExportParams {
    instance_id: u64,
    transfer: String,
    #[serde(default)]
    carrier: Carrier,
    /// This node's out-bucket, which the Hub made. Only for [`Carrier::Nats`].
    #[serde(default)]
    bucket: String,
    /// A production export of a split Instance's web release, with its workspace volume.
    #[serde(default)]
    split_web: bool,
}

#[derive(Debug, Deserialize)]
struct ImportParams {
    instance_id: u64,
    transfer: String,
    sha256: String,
    bytes: u64,
    #[serde(flatten)]
    arrival: Arrival,
    /// Where the Instance's Conn Server is published on this node; the export's proxy names the source node.
    #[serde(default)]
    conn: Option<super::conn::Conn>,
    /// The Instance's web server, when it serves web pages: its FrankenPHP configuration is written for this node.
    web: Option<super::render::Web>,
}

/// How an export reaches the destination, in the import's params.
#[derive(Debug, Default, Deserialize)]
pub(in crate::executor) struct Arrival {
    #[serde(default)]
    carrier: Carrier,
    /// The Hub's ticket for the source's export. Only for [`Carrier::Bulk`].
    #[serde(default)]
    ticket: Option<SignedTicket>,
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
    /// The artifact of a production import's release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artifact: Option<String>,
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
    let mut answer = json!({"container": receipt.container, "address": receipt.address});
    if let Some(artifact) = receipt.artifact {
        answer["artifact"] = json!(artifact);
    }
    Ok(Some(answer))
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

/// Where an export goes from this node.
enum Departure<'c> {
    /// This node's out-bucket.
    Nats {
        nats: &'c super::super::Nats,
        bucket: String,
    },
    /// The staged artifacts of this node's end of the bulk lane.
    Bulk(&'c Lane),
}

/// The export's name and where it goes, checked before any work.
fn export_params<'c>(
    ctx: &'c Context,
    params: &Value,
) -> Result<(ExportParams, Departure<'c>), String> {
    let p: ExportParams = parse(params)?;
    if !valid_transfer(&p.transfer) {
        return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
    }
    if p.carrier == Carrier::Bulk {
        let lane = super::super::bulk::lane(ctx)?;
        return Ok((p, Departure::Bulk(lane)));
    }
    if p.bucket != orbit_proto::object::out_bucket(&ctx.subject_prefix, &ctx.node) {
        return Err("params.bucket is not this node's out-bucket".into());
    }
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let bucket = p.bucket.clone();
    Ok((p, Departure::Nats { nats, bucket }))
}

/// Checks the size of the export in `file`, sends it on its way as `transfer`, and answers `{transfer, sha256, bytes}`,
/// with the `carrier` when that is the bulk lane: the order's id says nothing of how an earlier run of it went.
fn send_export(to: &Departure<'_>, transfer: &str, file: &Path) -> Result<Value, String> {
    let (sha256, bytes) = digest(file)?;
    if bytes > BYTE_LIMIT {
        return Err(format!(
            "instance.transfer_too_large: the export holds {bytes} bytes"
        ));
    }
    let mut receipt = json!({"transfer": transfer, "sha256": sha256, "bytes": bytes});
    match to {
        Departure::Nats { nats, bucket } => nats.runtime.block_on(async {
            let mut reader = tokio::fs::File::open(file)
                .await
                .map_err(|e| format!("open export: {e}"))?;
            let js = async_nats::jetstream::new(nats.client.clone());
            orbit_proto::object::write(&js, bucket, transfer, &mut reader, BYTE_LIMIT)
                .await
                .map(drop)
                .map_err(|e| format!("instance.transfer_send_failed: {e}"))
        })?,
        Departure::Bulk(lane) => {
            let stored = Stored { sha256, bytes };
            lane.stage(transfer, file, &stored)
                .map_err(|e| format!("instance.transfer_send_failed: {e}"))?;
            receipt[Carrier::PARAM] = json!(Carrier::Bulk);
        }
    }
    Ok(receipt)
}

/// Params [`ExportParams`]. Answers `{transfer, sha256, bytes}`. With `"flavor": "production"` the live release, the
/// shared volume and the release state go ([`production_export`]).
pub fn transfer_export(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if production(params) {
        return production_export(ctx, params);
    }
    development_export(ctx, params).map_err(ActionError::from)
}

fn development_export(ctx: &Context, params: &Value) -> Result<Value, String> {
    let (p, to) = export_params(ctx, params)?;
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
        send_export(&to, &p.transfer, &file)
    })();
    let _ = fs::remove_file(&file);
    result
}

/// The parts of a production export, in order.
const MANIFEST: &str = "manifest.json";
const SHARED: &str = "shared.tar.zst";
/// A split web export's live workspace volume, between [`SHARED`] and [`RELEASE`].
const WORKSPACE_PART: &str = "workspace.tar.zst";
const RELEASE: &str = "release.tar.zst";

/// Writes a tar whose parts stream straight from Incus: each part's header is written once its size is known, so no
/// part is staged twice on disk.
struct Bundle<W: Write + Seek> {
    out: W,
}

impl<W: Write + Seek> Bundle<W> {
    fn new(out: W) -> Self {
        Self { out }
    }

    /// Appends part `name` with the bytes `write` streams. Answers its size.
    fn part(
        &mut self,
        name: &str,
        write: impl FnOnce(&mut W) -> Result<(), String>,
    ) -> Result<u64, String> {
        let io = |e: std::io::Error| format!("write export part {name}: {e}");
        let head = self.out.stream_position().map_err(io)?;
        self.out.write_all(&[0; 512]).map_err(io)?;
        write(&mut self.out)?;
        let end = self.out.stream_position().map_err(io)?;
        let size = end - head - 512;
        let pad = (512 - size % 512) % 512;
        self.out
            .write_all(&vec![0; usize::try_from(pad).unwrap_or(0)])
            .map_err(io)?;
        let mut header = tar::Header::new_ustar();
        header.set_path(name).map_err(io)?;
        header.set_size(size);
        header.set_mode(0o600);
        header.set_mtime(0);
        header.set_entry_type(tar::EntryType::Regular);
        header.set_cksum();
        self.out.seek(SeekFrom::Start(head)).map_err(io)?;
        self.out.write_all(header.as_bytes()).map_err(io)?;
        self.out.seek(SeekFrom::Start(end + pad)).map_err(io)?;
        Ok(size)
    }

    fn finish(mut self) -> Result<W, String> {
        self.out
            .write_all(&[0; 1024])
            .and_then(|()| self.out.flush())
            .map_err(|e| format!("write export: {e}"))?;
        Ok(self.out)
    }
}

fn mismatch(detail: impl std::fmt::Display) -> String {
    format!("instance.transfer_archive_mismatch: {detail}")
}

/// One part of a received production export: where its bytes start in the file and how many there are.
#[derive(Debug, PartialEq, Eq)]
struct Span {
    offset: u64,
    size: u64,
}

/// The parts of a received production export.
#[derive(Debug, PartialEq, Eq)]
struct Spans {
    manifest: Span,
    shared: Span,
    /// A split web export's workspace volume.
    workspace: Option<Span>,
    release: Span,
}

/// The manifest, shared volume, (with `split_web`) workspace volume and release parts of a production export,
/// refusing anything else.
fn bundle_spans(file: &Path, split_web: bool) -> Result<Spans, String> {
    let parts: &[&str] = if split_web {
        &[MANIFEST, SHARED, WORKSPACE_PART, RELEASE]
    } else {
        &[MANIFEST, SHARED, RELEASE]
    };
    let mut archive = tar::Archive::new(File::open(file).map_err(|e| format!("open export: {e}"))?);
    let mut spans = Vec::new();
    for entry in archive.entries().map_err(mismatch)? {
        let entry = entry.map_err(mismatch)?;
        let header = entry.header();
        let path = entry.path_bytes().into_owned();
        let expected = parts.get(spans.len()).ok_or_else(|| {
            mismatch(format_args!(
                "the export holds more than {} parts",
                parts.len()
            ))
        })?;
        let limit = if spans.is_empty() {
            release::MANIFEST_LIMIT
        } else {
            BYTE_LIMIT
        };
        if header.entry_type() != tar::EntryType::Regular
            || path != expected.as_bytes()
            || entry.size() > limit
        {
            return Err(mismatch(format_args!(
                "part {} is not {expected}",
                spans.len() + 1
            )));
        }
        spans.push(Span {
            offset: entry.raw_file_position(),
            size: entry.size(),
        });
    }
    if spans.len() != parts.len() {
        return Err(mismatch("the export lacks a part"));
    }
    let release = spans.pop();
    let workspace = if split_web { spans.pop() } else { None };
    let mut spans = spans.into_iter();
    match (spans.next(), spans.next(), release) {
        (Some(manifest), Some(shared), Some(release)) => Ok(Spans {
            manifest,
            shared,
            workspace,
            release,
        }),
        _ => Err(mismatch("the export lacks a part")),
    }
}

/// The bytes of `span` in `file`.
fn span_reader(file: &Path, span: &Span) -> Result<std::io::Take<File>, String> {
    let mut f = File::open(file).map_err(|e| format!("open export: {e}"))?;
    f.seek(SeekFrom::Start(span.offset))
        .map_err(|e| format!("read export: {e}"))?;
    Ok(f.take(span.size))
}

/// The production export: the drained live release ([`release::transfer_drain`]), with its lock held, then its
/// manifest, shared volume and container into one tar, sent as the development export is.
fn production_export(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let (p, to) = export_params(ctx, params)?;
    let drained = release::transfer_drain(ctx, p.instance_id, &p.transfer, p.split_web)?;
    let file = archive(ctx, &p.transfer)?;
    let _ = fs::remove_file(&file);
    let result = (|| {
        let local = orbit_incus::Local::default();
        let mut bundle = Bundle::new(create_archive(&file)?);
        bundle.part(MANIFEST, |out| {
            out.write_all(&drained.manifest)
                .map_err(|e| format!("write export: {e}"))
        })?;
        bundle.part(SHARED, |out| {
            local
                .export_volume_zstd(
                    &drained.project,
                    &drained.pool,
                    &drained.volume,
                    out,
                    deadline(),
                )
                .map_err(incus::incus_error)
        })?;
        if let Some(workspace) = &drained.workspace {
            bundle.part(WORKSPACE_PART, |out| {
                local
                    .export_volume_zstd(&drained.project, &drained.pool, workspace, out, deadline())
                    .map_err(incus::incus_error)
            })?;
        }
        bundle.part(RELEASE, |out| {
            local
                .export_instance_zstd(&drained.project, &drained.container, out, deadline())
                .map_err(incus::incus_error)
        })?;
        bundle
            .finish()?
            .sync_all()
            .map_err(|e| format!("write export: {e}"))?;
        send_export(&to, &p.transfer, &file)
    })();
    let _ = fs::remove_file(&file);
    Ok(result?)
}

/// The import's name, digest and size, checked before any work.
fn check_import(transfer: &str, sha256: &str, bytes: u64) -> Result<(), String> {
    if !valid_transfer(transfer) {
        return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
    }
    if !valid_sha256(sha256) {
        return Err("params.sha256 is 64 lowercase hexadecimal characters".into());
    }
    if bytes == 0 || bytes > BYTE_LIMIT {
        return Err(format!("params.bytes is 1 to {BYTE_LIMIT}"));
    }
    Ok(())
}

/// Params [`ImportParams`]. Answers `{container, address}`. With `"flavor": "production"` the params are
/// [`release::TransferStageParams`] and the answer adds the release's `artifact` ([`production_import`]).
pub fn transfer_import(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if production(params) {
        return production_import(ctx, params);
    }
    development_import(ctx, params).map_err(ActionError::from)
}

fn development_import(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: ImportParams = parse(params)?;
    check_import(&p.transfer, &p.sha256, p.bytes)?;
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
        discard_received(ctx, p.arrival.carrier, &p.transfer);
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
        receive_export(
            ctx,
            nats,
            &p.arrival,
            &p.transfer,
            &p.sha256,
            p.bytes,
            &file,
        )?;
        crate::egress_policy::before_import(ctx, nats, p.instance_id)?;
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
        // The container names the source node's bridge gateway and mail target: it gets this node's before the first
        // start, so it boots with them. Keep Conn reachable from this agent for HTTP revokes before exposing it
        // on WireGuard. Then the container reserves the address this node's bridge gives it.
        let started = imported
            .and_then(|()| super::rebind::rewrite(ctx, &project, &name, p.web.as_ref()))
            .and_then(|()| match &p.conn {
                Some(conn) => {
                    super::conn::migrate_stopped_unit(&ctx.roles.effective(), &project, &name)?;
                    // The export names the source node: the Instance boots naming this one.
                    super::conn::write_orbit_instance(&project, &name, conn)?;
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
                    artifact: None,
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
    discard_received(ctx, p.arrival.carrier, &p.transfer);
    // The claim stays only while this import may have left a container behind.
    if result.is_ok() || matches!(incus::exists(&project, &name), Ok(false)) {
        let _ = fs::remove_file(&claim);
    }
    result
}

/// The production import: the export received and checked, its manifest checked against the Hub's record, then
/// the shared volume and the live release imported and started ([`release::transfer_stage`]). Anything of the Instance
/// already on this node is refused unless this transfer's own interrupted import made it.
fn production_import(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let p: release::TransferStageParams = parse(params)?;
    check_import(&p.transfer, &p.sha256, p.bytes)?;
    p.check()?;
    let nats = ctx
        .nats
        .as_ref()
        .ok_or("NATS is not available on this agent")?;
    let id = p.instance_id;
    let project = release::transfer_project(ctx);
    let name = release::transfer_container(id, &p.commit);
    let claim = import_claim(ctx, id)?;
    let receipt = import_receipt(ctx, id)?;
    if let Some(answer) = earlier_import(&receipt, &p.transfer, |container| {
        incus::exists(&project, container)
    })? {
        let _ = fs::remove_file(&claim);
        discard_received(ctx, p.arrival.carrier, &p.transfer);
        return Ok(answer);
    }
    clear_destination(
        &name,
        release::transfer_present(ctx, id, &name)?,
        claimed_by(&claim).as_deref(),
        &p.transfer,
        || release::transfer_discard(ctx, id).map_err(|e| e.to_string()),
    )?;
    write_claim(&claim, &p.transfer)?;
    let file = archive(ctx, &p.transfer)?;
    let _ = fs::remove_file(&file);
    let result = (|| -> Result<Value, ActionError> {
        receive_export(
            ctx,
            nats,
            &p.arrival,
            &p.transfer,
            &p.sha256,
            p.bytes,
            &file,
        )?;
        let spans = bundle_spans(&file, p.split_web)?;
        let mut text = Vec::new();
        span_reader(&file, &spans.manifest)?
            .read_to_end(&mut text)
            .map_err(|e| format!("read export: {e}"))?;
        let manifest: release::Manifest =
            serde_json::from_slice(&text).map_err(|e| mismatch(format_args!("manifest: {e}")))?;
        manifest.check(id, &p.commit, &p.artifact, p.split_web)?;
        let part = |span: &Span| -> Result<_, String> {
            Ok(release::Part {
                size: span.size,
                content: span_reader(&file, span)?,
            })
        };
        crate::egress_policy::before_import(ctx, nats, id)?;
        let staged = release::transfer_stage(
            ctx,
            &p,
            part(&spans.shared)?,
            spans.workspace.as_ref().map(part).transpose()?,
            part(&spans.release)?,
            &manifest.record,
        );
        let answer = staged.and_then(|answer| {
            write_receipt(
                &receipt,
                &Receipt {
                    transfer: p.transfer.clone(),
                    container: name.clone(),
                    address: answer["address"].as_str().unwrap_or_default().to_owned(),
                    artifact: Some(p.artifact.clone()),
                },
            )?;
            Ok(answer)
        });
        if answer.is_err() {
            // What this import made goes: containers, the shared volume, the folder, the upstream and the ACL.
            if let Err(e) = release::transfer_discard(ctx, id) {
                tracing::warn!(instance = id, error = %e, "remove a failed production import");
            }
        }
        answer
    })();
    let _ = fs::remove_file(&file);
    discard_received(ctx, p.arrival.carrier, &p.transfer);
    // The claim stays only while this import may have left something behind.
    if result.is_ok() || matches!(release::transfer_present(ctx, id, &name), Ok(false)) {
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
    let (project, name) = (project(&ctx.roles), container_name(p.instance_id));
    if super::conn::write_orbit_instance(&project, &name, &p.conn)? {
        super::conn::signal_reload(&project, &name);
    }
    super::conn::publish(&project, &name, &p.conn)?;
    Ok(json!({}))
}

#[derive(Debug, Deserialize)]
struct RestoreParams {
    instance_id: u64,
    transfer: String,
    /// The address the Hub records for the source container. The export dropped its reservation; a boot reserves it
    /// again and refuses (`instance.address_changed`) when the container comes up with another.
    address: String,
}

/// What the restore does with the Instance's sites: it leaves them for the Hub's rollback wake.
const RESTORE_VISITORS: super::power::Visitors = super::power::Visitors::Hold;

/// Params [`RestoreParams`]. Wakes or starts the exported source container again through the power path, at its
/// recorded address and with its sites left as they are, and drops the export. Answers `{container, address}`. With
/// `"flavor": "production"` the params are [`release::TransferRestoreParams`]: the source's live release serves again
/// with the work its drain stopped ([`release::transfer_restore`]).
pub fn transfer_restore(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if production(params) {
        let p: release::TransferRestoreParams = parse(params)?;
        if !valid_transfer(&p.transfer) {
            return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
        }
        return release::transfer_restore(ctx, &p);
    }
    development_restore(ctx, params).map_err(ActionError::from)
}

fn development_restore(ctx: &Context, params: &Value) -> Result<Value, String> {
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
    // leaves the sites: the Hub's rollback wake renders the stale units before it releases visitors.
    super::power::awake(ctx, p.instance_id, Some(&p.address), RESTORE_VISITORS)?;
    let address = address(&project, &name)?;
    Ok(json!({"container": name, "address": address}))
}

/// A seed archive: the export of a container that becomes a Project's default. This node reads it from the Hub's
/// artifact store over the bulk lane, or through the Hub's object relay from its own in-bucket, where the Hub copied it.
#[derive(Debug, Deserialize)]
pub(super) struct SeedArchive {
    pub name: String,
    pub sha256: String,
    pub bytes: u64,
    #[serde(default)]
    pub carrier: Carrier,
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
    let limit = std::time::Duration::from_secs(MOVE_SECONDS);
    let received = match seed.carrier {
        Carrier::Nats => nats.runtime.block_on(async {
            tokio::time::timeout(
                limit,
                receive(ctx, &nats.client, &seed.name, &file, seed.bytes),
            )
            .await
            .map_err(|_| "instance.seed_archive_receive_timeout: download exceeded its deadline")?
        }),
        Carrier::Bulk => super::super::bulk::lane(ctx).and_then(|lane| {
            let expected = Stored {
                sha256: seed.sha256.clone(),
                bytes: seed.bytes,
            };
            lane.download(&seed.name, &expected, limit)
                .map_err(|e| arrival_error("instance.seed_archive", "mismatch", &e))
                .and_then(|received| share(&received, &file))
                .map(|()| (expected.sha256, expected.bytes))
        }),
    };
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
    discard_received(ctx, seed.carrier, &seed.name);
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

/// Brings the export of an import's params into `file`, whole and with the digest and size the Hub recorded.
fn receive_export(
    ctx: &Context,
    nats: &super::super::Nats,
    arrival: &Arrival,
    transfer: &str,
    sha256: &str,
    bytes: u64,
    file: &Path,
) -> Result<(), String> {
    if arrival.carrier == Carrier::Nats {
        let received = nats
            .runtime
            .block_on(receive(ctx, &nats.client, transfer, file, bytes))?;
        if received != (sha256.to_owned(), bytes) {
            return Err(mismatch("the received export is not the one that was sent"));
        }
        return Ok(());
    }
    let ticket = arrival
        .ticket
        .as_ref()
        .ok_or("params.ticket is missing for an export over the bulk lane")?;
    let expected = Stored {
        sha256: sha256.to_owned(),
        bytes,
    };
    let limit = std::time::Duration::from_secs(MOVE_SECONDS);
    let received = super::super::bulk::lane(ctx)?
        .receive(ticket, &expected, limit)
        .map_err(|e| arrival_error("instance.transfer", "archive_mismatch", &e))?;
    share(&received, file)
}

/// The failure of a download over the bulk lane, as the import names it: `<family>_<mismatch>` for other content than
/// the Hub recorded, else `<family>_receive_failed`.
fn arrival_error(family: &str, mismatch: &str, error: &Error) -> String {
    let what = match error.code() {
        Some(code::DIGEST_MISMATCH | code::WRONG_ARTIFACT) => mismatch,
        _ => "receive_failed",
    };
    format!("{family}_{what}: {error}")
}

/// Names the received artifact `file` too, without copying its bytes. The lane keeps its own name for a run of the order
/// after this one, until [`discard_received`].
fn share(received: &Path, file: &Path) -> Result<(), String> {
    fs::hard_link(received, file).map_err(|e| format!("link {}: {e}", file.display()))
}

/// Removes what the bulk lane received as `name`: the order that used it answers now, whatever became of it.
fn discard_received(ctx: &Context, carrier: Carrier, name: &str) {
    if carrier == Carrier::Bulk
        && let Some(lane) = &ctx.lane
    {
        lane.discard(name);
    }
}

/// Reads object `transfer` from this node's in-bucket through the Hub's object relay into `file`, at most `limit`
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
    /// before the Hub's rollback wake renders them.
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
            artifact: None,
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

    fn write_bundle(path: &Path, parts: &[(&str, &[u8])]) {
        let mut bundle = Bundle::new(File::create(path).unwrap());
        for (name, bytes) in parts {
            let size = bundle
                .part(name, |out| out.write_all(bytes).map_err(|e| e.to_string()))
                .unwrap();
            assert_eq!(size, bytes.len() as u64);
        }
        bundle.finish().unwrap();
    }

    /// The production export streams each part and writes its header after it: a standard tar reader finds the manifest,
    /// the shared volume and the release in order, and the import reads each part's exact bytes in place.
    #[test]
    fn a_production_export_stages_three_parts_the_import_reads_back_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("op-transfer-1.tar.zst");
        let shared = vec![7u8; 1000];
        let live = b"\x28\xb5\x2f\xfdrelease".to_vec();
        write_bundle(
            &path,
            &[
                (MANIFEST, br#"{"instance_id":4}"#),
                (SHARED, &shared),
                (RELEASE, &live),
            ],
        );
        let names: Vec<String> = tar::Archive::new(File::open(&path).unwrap())
            .entries()
            .unwrap()
            .map(|e| e.unwrap().path().unwrap().display().to_string())
            .collect();
        assert_eq!(names, [MANIFEST, SHARED, RELEASE]);
        let Spans {
            manifest,
            shared: shared_span,
            workspace,
            release: live_span,
        } = bundle_spans(&path, false).unwrap();
        assert!(workspace.is_none());
        let read = |span: &Span| {
            let mut out = Vec::new();
            span_reader(&path, span)
                .unwrap()
                .read_to_end(&mut out)
                .unwrap();
            out
        };
        assert_eq!(read(&manifest), br#"{"instance_id":4}"#);
        assert_eq!(read(&shared_span), shared);
        assert_eq!(read(&live_span), live);
        // The digest the Hub checks covers the whole tar.
        assert_eq!(digest(&path).unwrap().1, fs::metadata(&path).unwrap().len());
    }

    /// An export with its parts out of order, a part missing, an extra part, or an oversized manifest is refused before
    /// anything is imported.
    #[test]
    fn a_production_export_of_another_shape_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.tar");
        let big = vec![b' '; usize::try_from(release::MANIFEST_LIMIT).unwrap() + 1];
        for parts in [
            vec![
                (SHARED, b"s".as_slice()),
                (MANIFEST, b"{}"),
                (RELEASE, b"r"),
            ],
            vec![(MANIFEST, b"{}".as_slice()), (SHARED, b"s")],
            vec![
                (MANIFEST, b"{}".as_slice()),
                (SHARED, b"s"),
                (RELEASE, b"r"),
                (RELEASE, b"r"),
            ],
            vec![(MANIFEST, big.as_slice()), (SHARED, b"s"), (RELEASE, b"r")],
        ] {
            write_bundle(&path, &parts);
            let err = bundle_spans(&path, false).unwrap_err();
            assert!(
                err.starts_with("instance.transfer_archive_mismatch"),
                "{err}"
            );
        }
        fs::write(&path, b"not a tar at all").unwrap();
        assert!(bundle_spans(&path, false).is_err());
    }

    /// A split web export carries the live workspace volume between the shared volume and the release; the import
    /// reads each of the four parts in place. A split web import refuses a three-part export, and a single-node import
    /// refuses a four-part one, before anything is imported.
    #[test]
    fn a_split_web_export_carries_its_workspace_volume() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("op-transfer-1.tar.zst");
        let shared = vec![7u8; 700];
        let workspace = vec![9u8; 1300];
        let live = b"release".to_vec();
        write_bundle(
            &path,
            &[
                (MANIFEST, br#"{"split_web":true}"#),
                (SHARED, &shared),
                (WORKSPACE_PART, &workspace),
                (RELEASE, &live),
            ],
        );
        let spans = bundle_spans(&path, true).unwrap();
        let read = |span: &Span| {
            let mut out = Vec::new();
            span_reader(&path, span)
                .unwrap()
                .read_to_end(&mut out)
                .unwrap();
            out
        };
        assert_eq!(read(&spans.manifest), br#"{"split_web":true}"#);
        assert_eq!(read(&spans.shared), shared);
        assert_eq!(read(spans.workspace.as_ref().unwrap()), workspace);
        assert_eq!(read(&spans.release), live);
        let err = bundle_spans(&path, false).unwrap_err();
        assert!(
            err.starts_with("instance.transfer_archive_mismatch"),
            "{err}"
        );

        for parts in [
            vec![
                (MANIFEST, b"{}".as_slice()),
                (SHARED, b"s"),
                (RELEASE, b"r"),
            ],
            vec![
                (MANIFEST, b"{}".as_slice()),
                (SHARED, b"s"),
                (RELEASE, b"r"),
                (WORKSPACE_PART, b"w"),
            ],
            vec![
                (MANIFEST, b"{}".as_slice()),
                (SHARED, b"s"),
                (WORKSPACE_PART, b"w"),
                (RELEASE, b"r"),
                (RELEASE, b"r"),
            ],
        ] {
            write_bundle(&path, &parts);
            let err = bundle_spans(&path, true).unwrap_err();
            assert!(
                err.starts_with("instance.transfer_archive_mismatch"),
                "{err}"
            );
        }
    }

    /// A redelivered production import answers the release's artifact from its receipt too.
    #[test]
    fn a_production_receipt_answers_the_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("instance-4.imported");
        write_receipt(
            &path,
            &Receipt {
                transfer: "op-transfer-1".into(),
                container: "instance-4-aaaaaaaaaaaa".into(),
                address: "10.253.2.40".into(),
                artifact: Some("sha256:b".into()),
            },
        )
        .unwrap();
        assert_eq!(
            earlier_import(&path, "op-transfer-1", |_| Ok(true)).unwrap(),
            Some(
                json!({"container": "instance-4-aaaaaaaaaaaa", "address": "10.253.2.40",
                "artifact": "sha256:b"})
            )
        );
    }

    /// A production order is told apart by its flavor and checked before any work: no drain without the node's own
    /// out-bucket, no import of a bad digest or release, no restore of a bad transfer name.
    #[test]
    fn production_orders_refuse_bad_params_before_any_work() {
        let ctx = crate::executor::tests::ctx();
        let err = transfer_export(
            &ctx,
            &json!({"flavor": "production", "instance_id": 4, "transfer": "op-transfer-1", "bucket": "other"}),
        )
        .unwrap_err();
        assert_eq!(err.message(), "params.bucket is not this node's out-bucket");
        let import = json!({
            "flavor": "production", "instance_id": 4, "transfer": "op-transfer-1", "sha256": "a".repeat(64),
            "bytes": 10, "commit": "a".repeat(40), "artifact": format!("sha256:{}", "b".repeat(64)),
            "application": "/srv/workspace", "web": {"root": "/srv/workspace/public", "application": "/srv/workspace"},
            "routes": [{"domain": "shop.orbit", "publication": "public"}], "health_path": "/up",
            "environment": "APP_KEY=x\n", "access": {},
        });
        for (key, bad, expected) in [
            ("sha256", json!("x"), "params.sha256"),
            ("bytes", json!(BYTE_LIMIT + 1), "params.bytes"),
            ("commit", json!("abc"), "params.commit"),
            ("health_path", json!("/"), "params.health_path"),
        ] {
            let mut p = import.clone();
            p[key] = bad;
            let err = transfer_import(&ctx, &p).unwrap_err();
            assert!(err.message().starts_with(expected), "{key}: {err}");
        }
        // The production import needs its release context; the development shape is refused.
        let err = transfer_import(
            &ctx,
            &json!({"flavor": "production", "instance_id": 4, "transfer": "op-transfer-1",
                "sha256": "a".repeat(64), "bytes": 10}),
        )
        .unwrap_err();
        assert!(err.message().starts_with("invalid params"), "{err}");
        let err = transfer_restore(
            &ctx,
            &json!({"flavor": "production", "instance_id": 4, "transfer": "x", "address": "10.253.0.30",
                "application": "/srv/workspace", "routes": [{"domain": "shop.orbit", "publication": "public"}],
                "health_path": "/up"}),
        )
        .unwrap_err();
        assert!(err.message().starts_with("params.transfer"), "{err}");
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
            carrier: Carrier::Nats,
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
            carrier: Carrier::Nats,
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
            carrier: Carrier::Nats,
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
            carrier: Carrier::Nats,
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
        assert_eq!(
            err.message(),
            "params.sha256 is 64 lowercase hexadecimal characters"
        );
        let err = transfer_import(
            &ctx,
            &json!({"instance_id": 3, "transfer": "operation-1", "sha256": "a".repeat(64), "bytes": 0}),
        )
        .unwrap_err();
        assert!(err.message().starts_with("params.bytes"), "{err}");
        // The Conn Server's place on this node is checked before any work too.
        let err = transfer_import(
            &ctx,
            &json!({"instance_id": 3, "transfer": "operation-1", "sha256": "a".repeat(64), "bytes": 1,
                "conn": {"listen": "10.44.0.11", "port": 80, "label": "x.shop", "title": "Shop"}}),
        )
        .unwrap_err();
        assert_eq!(err.message(), "params.conn.port must be 1024 or higher");
    }
}
