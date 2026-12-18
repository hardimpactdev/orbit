//! The broker handoff: moving the live NATS broker, with its populated JetStream store, to another node.
//!
//! Every function here takes paths, the handoff's folder ([`Handoff`]) and the host's service manager ([`Service`]),
//! never the agent's `Context` or a NATS client. The Technician's `broker.*` orders call them on a managed node, and
//! the Gateway calls them in-process when the source is the local agentless serving Hub ([`Systemd`] is its service
//! manager there). [`transfer`] is the encrypted archive and its staged WireGuard HTTPS pull.

pub mod transfer;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use chrono::{DateTime, Utc};
use orbit_broker_inspect::{effective_config, value_of};
use orbit_proto::hub_switch::{
    BrokerHandoffSide, BrokerHandoffStage, BrokerHandoffStep, BrokerManifest, HubSwitchError,
    valid_server_name,
};
use orbit_proto::nats::STORE_DIR;
use uuid::Uuid;

/// The broker's unit, named as nats-server names it.
pub const UNIT: &str = "nats-server.service";
/// The user and group the broker runs as.
pub const USER: &str = "nats";
/// The broker's config folder, file and WebSocket leaf PEM.
pub const ETC: &str = "/etc/nats";
pub const CONFIG: &str = "/etc/nats/nats.conf";
pub const PEM: &str = "/etc/nats/ws.pem";

/// The live files the role writes and the store it keeps. Tests point them at a scratch folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub etc: String,
    pub config: String,
    pub pem: String,
    pub unit_file: String,
    pub store: String,
}

impl Paths {
    /// The paths the read-only host read looks at.
    pub fn inspected(&self) -> orbit_broker_inspect::Paths {
        orbit_broker_inspect::Paths {
            config: self.config.clone(),
            unit_file: self.unit_file.clone(),
            store: self.store.clone(),
        }
    }
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            etc: ETC.into(),
            config: CONFIG.into(),
            pem: PEM.into(),
            unit_file: format!("/etc/systemd/system/{UNIT}"),
            store: STORE_DIR.into(),
        }
    }
}

/// The handoff's folder in the agent's state folder.
pub const HANDOFF_DIR: &str = "broker-handoff";

/// The handoff's markers. Each is a file written whole and synced before the step it guards.
pub mod marker {
    /// The source was fenced: only [`super::restart_fenced_source`] may ever start it again.
    pub const FENCED: &str = "fenced";
    /// The source began sending its archive: the destination may accept writes, so the source never restarts.
    pub const SERVED: &str = "served";
    /// The destination accepts writes (on the destination when it starts, on the source when it reports so).
    pub const ACCEPTED: &str = "accepted";
    /// A rollback restarted the fenced source: the staged export is never served again.
    pub const REVOKED: &str = "revoked";
    /// The source is retired for good.
    pub const RETIRED: &str = "retired";
    /// The destination holds the imported, verified store.
    pub const IMPORTED: &str = "imported";
}

const STAGE_FILE: &str = "stage.json";
const MANIFEST_FILE: &str = "manifest.json";
const ARCHIVE_FILE: &str = "archive.bin";
const IDENTITY_FILE: &str = "tls.json";
pub const KEPT_UNIT_FILE: &str = "nats-server.service";

/// One broker handoff's persisted stage, markers, archive and TLS identity.
#[derive(Debug, Clone)]
pub struct Handoff {
    dir: std::path::PathBuf,
}

/// Whether a rollback may start the fenced source broker again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRestart {
    /// No fenced source here (or a rollback already restarted it).
    NotFenced,
    /// Fenced, and the destination cannot have accepted writes: the source may start again.
    Allowed,
    /// Fenced, and the destination may accept writes: starting the source would split the broker.
    Forbidden(&'static str),
}

impl Handoff {
    pub fn new(dir: impl Into<std::path::PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// The handoff in the agent's state folder.
    pub fn in_state_dir(state: impl AsRef<Path>) -> Self {
        Self::new(state.as_ref().join(HANDOFF_DIR))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, name: &str) -> std::path::PathBuf {
        self.dir.join(name)
    }

    fn ensure_dir(&self) -> Result<(), String> {
        fs::create_dir_all(&self.dir)
            .and_then(|()| fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700)))
            .map_err(|e| format!("create {}: {e}", self.dir.display()))
    }

    fn publish(&self, name: &str, content: &[u8]) -> Result<(), String> {
        self.ensure_dir()?;
        orbit_atomic_file::publish_file(&self.path(name), content, 0o600)
            .map_err(|e| format!("write {}: {e}", self.path(name).display()))
    }

    /// Writes marker `name` and syncs it before anything it guards happens.
    pub fn mark(&self, name: &str, operation: Uuid) -> Result<(), String> {
        self.publish(name, operation.to_string().as_bytes())
    }

    pub fn marked(&self, name: &str) -> bool {
        self.path(name).exists()
    }

    /// The persisted stage, `None` when nothing is staged.
    ///
    /// # Errors
    ///
    /// The stage file is unreadable or inconsistent.
    pub fn stage(&self) -> Result<Option<BrokerHandoffStage>, String> {
        let path = self.path(STAGE_FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        let stage: BrokerHandoffStage =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse {}: {e}", path.display()))?;
        stage
            .validate_shape()
            .map_err(|e| format!("check {}: {e}", path.display()))?;
        Ok(Some(stage))
    }

    /// Persists `stage` before anything acts on it. The same stage again is a replay (`Ok(true)`). A handoff of
    /// another Operation replaces only a finished one, which is kept aside.
    ///
    /// # Errors
    ///
    /// The stage is invalid at `now`, conflicts with the staged one, or cannot be persisted.
    pub fn save_stage(
        &self,
        stage: &BrokerHandoffStage,
        now: DateTime<Utc>,
    ) -> Result<bool, String> {
        if let Some(existing) = self.stage()? {
            if existing.operation_id == stage.operation_id {
                if &existing == stage {
                    return Ok(true);
                }
                return Err(HubSwitchError::ConflictingReplay.to_string());
            }
            let finished = [marker::RETIRED, marker::ACCEPTED, marker::REVOKED]
                .iter()
                .any(|m| self.marked(m));
            if !finished && now < existing.deadline {
                return Err(format!(
                    "broker handoff {} is still staged here",
                    existing.operation_id
                ));
            }
            if finished || !self.marked(marker::FENCED) {
                let aside = self
                    .dir
                    .with_file_name(format!("{HANDOFF_DIR}-{}", existing.operation_id));
                fs::rename(&self.dir, &aside)
                    .map_err(|e| format!("keep the finished handoff aside: {e}"))?;
            } else {
                return Err(format!(
                    "broker handoff {} fenced this broker and never finished; it needs a rollback or retirement",
                    existing.operation_id
                ));
            }
        }
        stage
            .validate(now)
            .map_err(|e| format!("invalid broker handoff stage: {e}"))?;
        let bytes = serde_json::to_vec_pretty(stage).map_err(|e| e.to_string())?;
        self.publish(STAGE_FILE, &bytes)?;
        Ok(false)
    }

    /// The staged handoff `step` belongs to, on `side`.
    fn bound(&self, step: &BrokerHandoffStep, source: bool) -> Result<BrokerHandoffStage, String> {
        step.validate().map_err(|e| e.to_string())?;
        let stage = self
            .stage()?
            .ok_or("no broker handoff is staged here; stage it while the old broker runs")?;
        if stage.operation_id != step.operation_id {
            return Err(HubSwitchError::OperationMismatch.to_string());
        }
        if matches!(stage.side, BrokerHandoffSide::Source { .. }) != source {
            return Err(format!(
                "this node is staged as the handoff's {}",
                if source { "destination" } else { "source" }
            ));
        }
        Ok(stage)
    }

    /// The exported manifest, when the archive beside it is present.
    pub fn manifest(&self) -> Result<Option<BrokerManifest>, String> {
        let path = self.path(MANIFEST_FILE);
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("parse {}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("read {}: {e}", path.display())),
        }
    }

    pub fn archive(&self) -> std::path::PathBuf {
        self.path(ARCHIVE_FILE)
    }

    /// Holds the handoff's lock (an exclusive `flock`) while the returned file lives. Serving the archive and a
    /// rollback's restart take it, so a restart never races a transfer.
    ///
    /// # Errors
    ///
    /// The lock file cannot be opened or locked.
    pub fn lock(&self) -> Result<fs::File, String> {
        self.ensure_dir()?;
        let path = self.path("lock");
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|e| format!("open {}: {e}", path.display()))?;
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
            .map_err(|e| format!("lock {}: {e}", path.display()))?;
        Ok(file)
    }

    /// Whether a rollback may start the fenced source again. Read under [`Self::lock`].
    pub fn source_restart(&self) -> SourceRestart {
        if !self.marked(marker::FENCED) || self.marked(marker::REVOKED) {
            SourceRestart::NotFenced
        } else if self.marked(marker::ACCEPTED) {
            SourceRestart::Forbidden("the destination accepts writes")
        } else if self.marked(marker::SERVED) {
            SourceRestart::Forbidden("the archive went to the destination, which may accept writes")
        } else if self.marked(marker::RETIRED) {
            SourceRestart::Forbidden("the source broker is retired")
        } else {
            SourceRestart::Allowed
        }
    }

    fn operation(&self) -> Uuid {
        self.stage()
            .ok()
            .flatten()
            .map_or(Uuid::nil(), |s| s.operation_id)
    }
}

/// The broker unit on the host, as the handoff drives it. [`System`] is the node; tests use a fake.
pub trait Service {
    /// The unit's live main process.
    fn unit_pid(&self) -> Result<Option<u32>, String>;
    /// `systemctl mask`: nothing, not even `Restart=always`, starts the unit again.
    fn unit_mask(&self) -> Result<(), String>;
    fn unit_unmask(&self) -> Result<(), String>;
    fn unit_stop(&self) -> Result<(), String>;
    /// `systemctl daemon-reload`.
    fn unit_reload(&self) -> Result<(), String>;
    /// Enables and starts the unit.
    fn unit_start(&self) -> Result<(), String>;
    /// Waits until process `pid` has exited, at most `budget`.
    fn wait_exit(&self, pid: u32, budget: std::time::Duration) -> Result<(), String>;
    /// Gives the store tree to the broker's user.
    fn own_store(&self, path: &Path) -> Result<(), String>;
}

/// Whether the unit is masked: its unit file is a link to `/dev/null`.
pub fn masked(paths: &Paths) -> bool {
    fs::read_link(&paths.unit_file).is_ok_and(|target| target == Path::new("/dev/null"))
}

pub fn store_populated(store: &Path) -> Result<bool, String> {
    match fs::read_dir(store) {
        Ok(mut entries) => Ok(entries.next().is_some()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("read {}: {e}", store.display())),
    }
}

/// What a fence did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fenced {
    /// The broker process the fence stopped and saw exit.
    pub stopped: Option<u32>,
    pub replay: bool,
}

/// `broker.source_fence`: marks the source fenced, keeps its unit file aside, masks the unit (a plain `disable` would
/// leave `Restart=always` and any other start in force), stops it, and waits until its process has actually exited.
pub fn fence_source(
    paths: &Paths,
    handoff: &Handoff,
    step: &BrokerHandoffStep,
    service: &impl Service,
    budget: std::time::Duration,
) -> Result<Fenced, String> {
    let stage = handoff.bound(step, true)?;
    for (name, why) in [
        (marker::RETIRED, "the source broker is retired"),
        (
            marker::REVOKED,
            "a rollback restarted the source; stage the handoff again",
        ),
    ] {
        if handoff.marked(name) {
            return Err(why.into());
        }
    }
    if handoff.marked(marker::FENCED) && masked(paths) && service.unit_pid()?.is_none() {
        return Ok(Fenced {
            stopped: None,
            replay: true,
        });
    }
    // First: from here on only the guarded restart may ever start this broker again.
    handoff.mark(marker::FENCED, stage.operation_id)?;
    let pid = service.unit_pid()?;
    if !masked(paths)
        && let Ok(unit) = fs::read(&paths.unit_file)
    {
        // `systemctl mask` cannot link over a unit file in /etc/systemd/system: keep it for a guarded restart.
        handoff.publish(KEPT_UNIT_FILE, &unit)?;
        fs::remove_file(&paths.unit_file)
            .map_err(|e| format!("remove {}: {e}", paths.unit_file))?;
    }
    service.unit_mask()?;
    if !masked(paths) {
        return Err(format!("{UNIT} is not masked after systemctl mask"));
    }
    service.unit_stop()?;
    if let Some(pid) = pid {
        service.wait_exit(pid, budget)?;
    }
    if let Some(still) = service.unit_pid()? {
        return Err(format!("the fenced broker still runs as process {still}"));
    }
    Ok(Fenced {
        stopped: pid,
        replay: false,
    })
}

/// `broker.export`: archives the fenced, stopped store whole, sealed under the operation key, beside its manifest.
/// Answers the existing manifest on a replay. Never reads a store a broker may still write.
pub fn export_store(
    paths: &Paths,
    handoff: &Handoff,
    step: &BrokerHandoffStep,
    service: &impl Service,
) -> Result<BrokerManifest, String> {
    let stage = handoff.bound(step, true)?;
    if !(handoff.marked(marker::FENCED) && masked(paths)) {
        return Err("the source is not fenced; a live JetStream store is never copied".into());
    }
    if let Some(pid) = service.unit_pid()? {
        return Err(format!(
            "the broker still runs as process {pid}; a live JetStream store is never copied"
        ));
    }
    if let Some(manifest) = handoff.manifest()?
        && handoff.archive().exists()
    {
        return Ok(manifest);
    }
    let key = stage.key.bytes().map_err(|e| e.to_string())?;
    let server_name = effective_config(Path::new(&paths.config))
        .and_then(|text| value_of(&text, "server_name"))
        .filter(|name| valid_server_name(name));
    handoff.ensure_dir()?;
    let manifest = transfer::export(
        Path::new(&paths.store),
        &key,
        stage.operation_id,
        server_name,
        &handoff.archive(),
    )?;
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    handoff.publish(MANIFEST_FILE, &bytes)?;
    Ok(manifest)
}

/// Imports a pulled `archive` checked against `manifest` into the stopped destination: decrypts and validates into
/// private staging beside the store, gives it to the broker's user, and promotes it with one rename. Never replaces a
/// store that holds data or one a broker runs on. Answers whether it imported (`false` on a replay).
pub fn import_store(
    paths: &Paths,
    handoff: &Handoff,
    step: &BrokerHandoffStep,
    archive: &Path,
    manifest: &BrokerManifest,
    service: &impl Service,
) -> Result<bool, String> {
    let stage = handoff.bound(step, false)?;
    let store = Path::new(&paths.store);
    if handoff.marked(marker::IMPORTED) && store_populated(store)? {
        return Ok(false);
    }
    if manifest.operation_id != stage.operation_id {
        return Err("the manifest belongs to another operation".into());
    }
    if let Some(pid) = service.unit_pid()? {
        return Err(format!(
            "a broker runs here as process {pid}; the import never replaces a live store"
        ));
    }
    if store_populated(store)? {
        return Err(format!(
            "{} already holds data; the import never overwrites it",
            store.display()
        ));
    }
    let parent = store.parent().ok_or("the store has no parent folder")?;
    let staging = parent.join(format!(".nats-import-{}", stage.operation_id));
    if staging.exists() {
        // Ours by name: an import a restart cut off.
        fs::remove_dir_all(&staging).map_err(|e| format!("clear {}: {e}", staging.display()))?;
    }
    let key = stage.key.bytes().map_err(|e| e.to_string())?;
    let restored = transfer::import(archive, manifest, &key, &staging)?;
    let promoted = (|| {
        service.own_store(&restored)?;
        fs::set_permissions(&restored, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("protect {}: {e}", restored.display()))?;
        if store.exists() {
            // Empty, as checked above.
            fs::remove_dir(store).map_err(|e| format!("remove {}: {e}", store.display()))?;
        }
        fs::rename(&restored, store).map_err(|e| format!("promote the store: {e}"))?;
        transfer::sync_dir(parent)
    })();
    let _ = fs::remove_dir_all(&staging);
    promoted?;
    handoff.mark(marker::IMPORTED, stage.operation_id)?;
    Ok(true)
}

/// `broker.pull_import`: the destination's staged pull from the source over WireGuard HTTPS, then [`import_store`].
/// Tries again while the source has not exported, until the stage's deadline. Needs no NATS.
pub fn pull_import(
    paths: &Paths,
    handoff: &Handoff,
    step: &BrokerHandoffStep,
    service: &impl Service,
) -> Result<BrokerManifest, String> {
    let stage = handoff.bound(step, false)?;
    if handoff.marked(marker::IMPORTED)
        && let Some(manifest) = handoff.manifest()?
    {
        return Ok(manifest);
    }
    let pull = puller(&stage)?;
    handoff.ensure_dir()?;
    let (manifest, archive) = pull.pull(handoff.dir(), stage.deadline)?;
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    handoff.publish(MANIFEST_FILE, &bytes)?;
    import_store(paths, handoff, step, &archive, &manifest, service)?;
    let _ = fs::remove_file(&archive);
    Ok(manifest)
}

fn puller(stage: &BrokerHandoffStage) -> Result<transfer::Pull, String> {
    let BrokerHandoffSide::Destination {
        source,
        certificate_sha256,
    } = &stage.side
    else {
        return Err("this node is staged as the handoff's source".into());
    };
    Ok(transfer::Pull {
        source: *source,
        certificate_sha256: certificate_sha256.clone(),
        operation: stage.operation_id,
        key: zeroize::Zeroizing::new(*stage.key.bytes().map_err(|e| e.to_string())?),
    })
}

/// `broker.activate`: starts the imported broker while the stage authorizes it, recording first that the destination
/// accepts writes. Answers whether it started it (`false` on a replay).
pub fn activate_broker(
    handoff: &Handoff,
    step: &BrokerHandoffStep,
    service: &impl Service,
    now: DateTime<Utc>,
) -> Result<bool, String> {
    let stage = handoff.bound(step, false)?;
    if !handoff.marked(marker::IMPORTED) {
        return Err("the store is not imported and verified yet; the broker stays stopped".into());
    }
    let accepted = handoff.marked(marker::ACCEPTED);
    if accepted && service.unit_pid()?.is_some() {
        return Ok(false);
    }
    if !accepted && now >= stage.deadline {
        return Err("the handoff deadline passed; activation is no longer authorized".into());
    }
    handoff.mark(marker::ACCEPTED, stage.operation_id)?;
    service.unit_start()?;
    if service.unit_pid()?.is_none() {
        return Err(format!("{UNIT} did not start"));
    }
    Ok(true)
}

/// Tells the source that the destination accepts writes, over the same WireGuard HTTPS channel.
pub fn report_accepted(handoff: &Handoff, step: &BrokerHandoffStep) -> Result<(), String> {
    puller(&handoff.bound(step, false)?)?.report_accepted()
}

/// The longest pause between two attempts of [`receive`].
const RECEIVE_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_secs(5);

/// The destination's whole receipt after the fence, with no NATS to order it again: [`pull_import`], then
/// [`activate_broker`], then [`report_accepted`]. A failed attempt (a cut transfer, a timeout, a digest mismatch, an
/// import or start error) is tried again with a bounded back-off until the stage's deadline: once the source has begun
/// sending, it never restarts, so giving up would leave the fleet without a broker. A retry is safe: the source serves
/// the archive again and the import clears its own staging by name. Answers once the broker runs here.
///
/// # Errors
///
/// Nothing is staged as a destination here, or the deadline passed before the broker ran; the last attempt's error.
pub fn receive(
    paths: &Paths,
    handoff: &Handoff,
    step: &BrokerHandoffStep,
    service: &impl Service,
) -> Result<(), String> {
    let stage = handoff.bound(step, false)?;
    let mut delay = std::time::Duration::from_millis(100);
    loop {
        let attempt = pull_import(paths, handoff, step, service)
            .and_then(|_| activate_broker(handoff, step, service, Utc::now()));
        match attempt {
            Ok(_) => break,
            Err(err) => {
                let Ok(left) = (stage.deadline - Utc::now()).to_std() else {
                    return Err(format!("the handoff deadline passed: {err}"));
                };
                tracing::warn!(%err, operation = %stage.operation_id, "receive the moved broker; trying again");
                // A bounded back-off against a remote that has nothing to notify us with.
                std::thread::sleep(delay.min(left));
                delay = (delay * 2).min(RECEIVE_BACKOFF_MAX);
            }
        }
    }
    if let Err(err) = report_accepted(handoff, step) {
        // The source's own guard already refuses a restart once it served the archive.
        tracing::warn!(%err, "tell the source broker that this one accepts writes");
    }
    Ok(())
}

/// `broker.retire`: on the fenced source, stops serving, removes the staged archive and TLS identity, and keeps the
/// broker masked for good. The store stays as it is. Answers whether it retired (`false` on a replay).
pub fn retire_source(
    paths: &Paths,
    handoff: &Handoff,
    step: &BrokerHandoffStep,
    service: &impl Service,
) -> Result<bool, String> {
    let stage = handoff.bound(step, true)?;
    let _lock = handoff.lock()?;
    if handoff.marked(marker::RETIRED) {
        return Ok(false);
    }
    if !handoff.marked(marker::FENCED) || handoff.marked(marker::REVOKED) {
        return Err("the source broker is not fenced; only a fenced broker retires".into());
    }
    if !masked(paths) || service.unit_pid()?.is_some() {
        return Err(format!("{UNIT} is not masked and stopped"));
    }
    handoff.mark(marker::RETIRED, stage.operation_id)?;
    for name in [ARCHIVE_FILE, IDENTITY_FILE] {
        let _ = fs::remove_file(handoff.path(name));
    }
    Ok(true)
}

/// A rollback's only way to start a fenced source again, and only while [`Handoff::source_restart`] allows it:
/// under the handoff's lock it revokes the staged export first, so no archive leaves afterwards, then unmasks, puts
/// the kept unit file back and starts the broker. Anything else (no fence, or a destination that may accept writes)
/// starts nothing. Answers the decision.
pub fn restart_fenced_source(
    paths: &Paths,
    handoff: &Handoff,
    service: &impl Service,
) -> Result<SourceRestart, String> {
    if !handoff.marked(marker::FENCED) {
        return Ok(SourceRestart::NotFenced);
    }
    let _lock = handoff.lock()?;
    let decision = handoff.source_restart();
    if decision != SourceRestart::Allowed {
        return Ok(decision);
    }
    handoff.mark(marker::REVOKED, handoff.operation())?;
    service.unit_unmask()?;
    if let Ok(unit) = fs::read(handoff.path(KEPT_UNIT_FILE)) {
        orbit_atomic_file::publish_file(Path::new(&paths.unit_file), &unit, 0o644)
            .map_err(|e| format!("restore {}: {e}", paths.unit_file))?;
    }
    service.unit_reload()?;
    service.unit_start()?;
    Ok(SourceRestart::Allowed)
}

/// The source's staged export as its HTTPS listener serves it.
pub struct SourceExport {
    handoff: Handoff,
}

impl SourceExport {
    pub fn new(handoff: Handoff) -> Self {
        Self { handoff }
    }
}

impl transfer::Exported for SourceExport {
    fn exported(&self) -> Option<(BrokerManifest, std::path::PathBuf)> {
        let manifest = self.handoff.manifest().ok().flatten()?;
        let archive = self.handoff.archive();
        archive.exists().then_some((manifest, archive))
    }

    fn serving(&self) -> Result<(), String> {
        let _lock = self.handoff.lock()?;
        if self.handoff.marked(marker::REVOKED) || self.handoff.marked(marker::RETIRED) {
            return Err("the staged export was revoked".into());
        }
        // Before the first byte: from here the source never restarts on its own.
        self.handoff.mark(marker::SERVED, self.handoff.operation())
    }

    fn accepted(&self) -> Result<(), String> {
        let _lock = self.handoff.lock()?;
        self.handoff
            .mark(marker::ACCEPTED, self.handoff.operation())
    }

    fn done(&self) -> bool {
        [marker::RETIRED, marker::REVOKED, marker::ACCEPTED]
            .iter()
            .any(|m| self.handoff.marked(m))
    }
}

/// The source's HTTPS identity for the staged handoff, made at stage and kept for restarts. Answers it.
///
/// # Errors
///
/// It cannot be made, read or persisted.
pub fn source_identity(
    handoff: &Handoff,
    stage: &BrokerHandoffStage,
) -> Result<transfer::Identity, String> {
    let BrokerHandoffSide::Source { listen, .. } = &stage.side else {
        return Err("this node is staged as the handoff's destination".into());
    };
    let path = handoff.path(IDENTITY_FILE);
    if let Ok(bytes) = fs::read(&path) {
        return serde_json::from_slice(&bytes)
            .map_err(|e| format!("parse {}: {e}", path.display()));
    }
    let identity = transfer::Identity::generate(listen.ip())?;
    let bytes = serde_json::to_vec(&identity).map_err(|e| e.to_string())?;
    handoff.publish(IDENTITY_FILE, &bytes)?;
    Ok(identity)
}

/// Serves the source's staged export on `listener` until the stage's deadline or the handoff ends. Blocks.
///
/// # Errors
///
/// Nothing is staged as a source here, or serving fails.
pub fn serve_source(handoff: &Handoff, listener: std::net::TcpListener) -> Result<(), String> {
    let stage = handoff.stage()?.ok_or("no broker handoff is staged here")?;
    let BrokerHandoffSide::Source { puller, .. } = stage.side else {
        return Err("this node is staged as the handoff's destination".into());
    };
    let serve = transfer::Serve {
        operation: stage.operation_id,
        key: zeroize::Zeroizing::new(*stage.key.bytes().map_err(|e| e.to_string())?),
        puller,
        deadline: stage.deadline,
        identity: source_identity(handoff, &stage)?,
    };
    transfer::serve(listener, &serve, &SourceExport::new(handoff.clone()))
}

/// Waits until process `pid` has exited, at most `budget`, on a pidfd (Linux) or liveness check.
pub fn wait_exit(pid: u32, budget: std::time::Duration) -> Result<(), String> {
    let raw = i32::try_from(pid).map_err(|_| format!("process {pid} is out of range"))?;
    let pid_t = rustix::process::Pid::from_raw(raw).ok_or("process 0 is no process")?;
    #[cfg(target_os = "linux")]
    {
        let fd = match rustix::process::pidfd_open(pid_t, rustix::process::PidfdFlags::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::SRCH) => return Ok(()),
            Err(e) => return Err(format!("watch process {pid}: {e}")),
        };
        // A pidfd becomes readable when its process exits: a wait, not a poll loop.
        let deadline = std::time::Instant::now() + budget;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let timeout = rustix::event::Timespec::try_from(left)
                .map_err(|_| "the exit budget is out of range")?;
            let mut fds = [rustix::event::PollFd::new(
                &fd,
                rustix::event::PollFlags::IN,
            )];
            match rustix::event::poll(&mut fds, Some(&timeout)) {
                Ok(0) => {
                    return Err(format!("process {pid} has not exited after {budget:?}"));
                }
                Ok(_) => return Ok(()),
                Err(rustix::io::Errno::INTR) => {}
                Err(e) => return Err(format!("wait for process {pid}: {e}")),
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let deadline = std::time::Instant::now() + budget;
        loop {
            match rustix::process::test_kill_process(pid_t) {
                Err(rustix::io::Errno::SRCH) => return Ok(()),
                Ok(()) | Err(rustix::io::Errno::PERM) => {
                    if std::time::Instant::now() >= deadline {
                        return Err(format!("process {pid} has not exited after {budget:?}"));
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => return Err(format!("wait for process {pid}: {e}")),
            }
        }
    }
}

/// The host's own systemd and `chown`, run directly: the service manager of a host without a Technician, such as the
/// local agentless serving Hub. Every argument is a fixed unit name or a store path; none is secret.
#[derive(Debug, Clone, Copy, Default)]
pub struct Systemd;

impl Systemd {
    fn run(program: &str, args: &[&str]) -> Result<String, String> {
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("run {program}: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(format!(
                "{program} {} failed ({}): {}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ))
        }
    }

    fn systemctl(args: &[&str]) -> Result<String, String> {
        let mut all = vec!["--no-ask-password"];
        all.extend_from_slice(args);
        Self::run("systemctl", &all)
    }
}

impl Service for Systemd {
    fn unit_pid(&self) -> Result<Option<u32>, String> {
        let out = Self::systemctl(&["show", "--property=MainPID", "--value", UNIT])?;
        Ok(out.trim().parse::<u32>().ok().filter(|&pid| pid != 0))
    }

    fn unit_mask(&self) -> Result<(), String> {
        Self::systemctl(&["mask", UNIT]).map(drop)
    }

    fn unit_unmask(&self) -> Result<(), String> {
        Self::systemctl(&["unmask", UNIT]).map(drop)
    }

    fn unit_stop(&self) -> Result<(), String> {
        Self::systemctl(&["stop", UNIT]).map(drop)
    }

    fn unit_reload(&self) -> Result<(), String> {
        Self::systemctl(&["daemon-reload"]).map(drop)
    }

    fn unit_start(&self) -> Result<(), String> {
        Self::systemctl(&["enable", "--now", UNIT]).map(drop)
    }

    fn wait_exit(&self, pid: u32, budget: std::time::Duration) -> Result<(), String> {
        wait_exit(pid, budget)
    }

    fn own_store(&self, path: &Path) -> Result<(), String> {
        let path = path.to_str().ok_or("the store path is not UTF-8")?;
        Self::run(
            "chown",
            &["-R", "--no-dereference", &format!("{USER}:{USER}"), path],
        )
        .map(drop)
    }
}
