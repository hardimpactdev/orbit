//! The release side of a production `instance.transfer_export`, `instance.transfer_import` and
//! `instance.transfer_restore` (`"flavor": "production"`): only the live release moves, with the Instance's shared
//! volume and its release state.
//!
//! - [`drain`] on the source: records which Process units and Schedule timers ran, stops them (timers first, then
//!   the Processes), points the Instance's upstream at no release so its Routes answer 503, then stops the live
//!   release ([`Releases::retire`]: wakes a sleeping one, clears `boot.autostart`, waits for running Schedule runs)
//!   and drops the address its NIC reserves. Every source container, the volume and the folder stay.
//! - [`stage`] on the destination: imports `instance-<id>-shared` and the live release, writes the `live` link,
//!   `inventory.json` (no `old`) and the release's record, checks the release's artifact digest, installs the
//!   destination's `.env`, web server, Processes and Schedules, checks readiness and only then records the upstream
//!   and starts the work. A failure removes what it made.
//! - [`restore`] on the source: starts the live release at its recorded address, checks readiness, points the
//!   upstream back at it and restarts exactly the work [`drain`] recorded.
//!
//! A split Instance moves only with an explicit `split_web` in the order, and only its web release moves:
//!
//! - [`drain_live`] first checks the web release's volumes and mounts ([`check_split_web`]); its writable workspace
//!   volume goes with the export. Without `split_web` a split Instance is still refused.
//! - [`stage`] imports the workspace volume before the release, mounts it and the shared volume as on the source, and
//!   installs only the web server ([`install_destination`]): never a Process or a Schedule timer.
//! - On the retained worker, [`quiesce_worker`] records the work once per transfer, stops the timers and non-exposed
//!   Processes (exposed SSR/Nightwatch keep serving) and drains Schedule runs and their reports; [`restore_worker`]
//!   restarts, once, only the units that were enabled or running before it.
//!
//! [`Handover`] is the node's side of these steps, so their order is tested without Incus.

use orbit_proto::ActionError;

use std::fs;
use std::io::Read;
use std::time::{Duration, Instant};

use orbit_incus::{BackupTarget, Local};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::super::Context;
use super::super::super::roles::instances;
use super::super::render::Web;
use super::super::{exec, incus};
use super::flow::{Record, Releases, Unit, UnitState, short};
use super::node::{self, LinkCheck, Lock, Node, Paths};
use super::{RouteSpec, in_workspace, is_commit};

/// The longest an import of the volume or the release may take.
const IMPORT_SECONDS: u64 = 3600;
/// The largest manifest an export carries.
pub const MANIFEST_LIMIT: u64 = 1 << 20;

/// What an export says about the release it carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub instance_id: u64,
    /// The full commit of the live release.
    pub live: String,
    /// The live release's record (`.release/<container>.json`).
    pub record: Record,
    /// The live release is the web release of a split Instance: the export also carries its workspace volume.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub split_web: bool,
}

impl Manifest {
    /// Refuses a manifest of another Instance, another live commit, another artifact or another shape than the
    /// Gateway records.
    pub fn check(
        &self,
        instance_id: u64,
        commit: &str,
        artifact: &str,
        split_web: bool,
    ) -> Result<(), ActionError> {
        if self.instance_id != instance_id
            || self.live != commit
            || self.record.artifact != artifact
            || self.split_web != split_web
        {
            return Err(ActionError::coded(
                "instance.transfer_archive_mismatch",
                "the export carries another release than the Gateway records",
            ));
        }
        Ok(())
    }
}

/// The node's side of a production handover. Each step is safe to repeat.
pub trait Handover {
    /// The work an earlier drain of `transfer` recorded, if any.
    fn saved_work(&mut self, transfer: &str) -> Result<Option<Vec<UnitState>>, ActionError>;
    fn save_work(&mut self, transfer: &str, work: &[UnitState]) -> Result<(), ActionError>;
    fn forget_work(&mut self) -> Result<(), ActionError>;
    /// The release's Process units and Schedule timers as they run now.
    fn capture_work(&mut self, sha: &str) -> Result<Vec<UnitState>, ActionError>;
    /// Stops timers first and waits for their runs, then the Processes.
    fn stop_work(&mut self, sha: &str, units: &[String]) -> Result<(), ActionError>;
    /// Points the Instance's upstream at the release at `address`, or at none (503).
    fn upstream(&mut self, address: Option<&str>) -> Result<(), ActionError>;
    /// Stops the release: wakes a sleeping one, clears autostart, waits for Schedule runs.
    fn retire(&mut self, sha: &str) -> Result<(), ActionError>;
    /// Drops the address the release's NIC reserves.
    fn unpin(&mut self, sha: &str) -> Result<(), ActionError>;
    /// Starts the release, reserving `pin` first when given. Answers the address it came up with.
    fn boot(&mut self, sha: &str, pin: Option<&str>) -> Result<String, ActionError>;
    /// Readiness: commit, links, web server, PHP extensions, three exact 200s. Answers the address.
    fn ready(&mut self, sha: &str) -> Result<String, ActionError>;
    /// Enables and starts the running units and the web server, then sets autostart.
    fn enable(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError>;
    fn restore_work(&mut self, sha: &str, units: &[UnitState]) -> Result<(), ActionError>;
    /// Waits for the Schedule runs that started before the timers stopped and queues the run reports the release
    /// still holds, leaving the release running.
    fn drain_runs(&mut self, sha: &str) -> Result<(), ActionError>;
}

/// The source's drain. The work is recorded once per transfer: a repeat after the stop must not record it stopped.
pub fn drain(m: &mut impl Handover, transfer: &str, sha: &str) -> Result<(), ActionError> {
    let work = match m.saved_work(transfer)? {
        Some(work) => work,
        None => {
            let work = m.capture_work(sha)?;
            m.save_work(transfer, &work)?;
            work
        }
    };
    let names: Vec<String> = work.iter().map(|u| u.name.clone()).collect();
    m.stop_work(sha, &names)?;
    m.upstream(None)?;
    m.retire(sha)?;
    m.unpin(sha)
}

/// The retained worker's quiesce for a split web transfer: its work is recorded once per transfer, so a repeated
/// drain never records the units it already stopped. Timers and non-exposed Processes stop; the exposed services
/// (SSR, Nightwatch) keep serving. Schedule runs already started finish and their reports are queued. Answers the
/// recorded work.
pub fn quiesce_worker(
    m: &mut impl Handover,
    transfer: &str,
    sha: &str,
    exposed: &[orbit_proto::production::ExposedService],
) -> Result<Vec<UnitState>, ActionError> {
    let work = match m.saved_work(transfer)? {
        Some(work) => work,
        None => {
            let work = m.capture_work(sha)?;
            m.save_work(transfer, &work)?;
            work
        }
    };
    let to_stop = super::split::non_exposed_units(&work, exposed);
    if !to_stop.is_empty() {
        m.stop_work(sha, &to_stop)?;
    }
    m.drain_runs(sha)?;
    Ok(work)
}

/// Restarts, once, the work [`quiesce_worker`] recorded for `transfer`: only the units that were enabled or running
/// before it, then the record goes. A repeat, or a transfer that recorded nothing here, restarts nothing. Answers the
/// units it restored.
pub fn restore_worker(
    m: &mut impl Handover,
    transfer: &str,
    sha: &str,
) -> Result<Vec<UnitState>, ActionError> {
    let Some(work) = m.saved_work(transfer)? else {
        return Ok(Vec::new());
    };
    let restored: Vec<UnitState> = work.into_iter().filter(|u| u.enabled || u.active).collect();
    if !restored.is_empty() {
        m.restore_work(sha, &restored)?;
    }
    m.forget_work()?;
    Ok(restored)
}

/// The source's restore: the live release serves again at `address`, with the work the drain recorded.
pub fn restore(
    m: &mut impl Handover,
    transfer: &str,
    sha: &str,
    address: &str,
) -> Result<String, ActionError> {
    let booted = m.boot(sha, Some(address))?;
    if booted != address {
        return Err(ActionError::coded(
            "instance.address_changed",
            format_args!("the release came up at {booted}, not at {address}"),
        ));
    }
    let ip = m.ready(sha)?;
    m.upstream(Some(&ip))?;
    m.enable(sha, &[])?;
    if let Some(work) = m.saved_work(transfer)? {
        m.restore_work(sha, &work)?;
    }
    m.forget_work()?;
    Ok(ip)
}

/// The destination's start of an imported release: boot, install this node's files, readiness, then the upstream
/// and the work.
pub fn bring_up<M: Handover>(
    m: &mut M,
    sha: &str,
    install: impl FnOnce(&mut M) -> Result<Vec<Unit>, ActionError>,
) -> Result<String, ActionError> {
    m.boot(sha, None)?;
    let units = install(m)?;
    let ip = m.ready(sha)?;
    m.upstream(Some(&ip))?;
    m.enable(sha, &units)?;
    Ok(ip)
}

/// The release on this node with what its readiness check needs.
struct Here<'n, 'a> {
    node: &'n mut Node<'a>,
    ready: Option<Readiness<'n>>,
}

struct Readiness<'p> {
    application: &'p str,
    health_path: &'p str,
    routes: &'p [RouteSpec],
}

#[derive(Debug, Serialize, Deserialize)]
struct SavedWork {
    transfer: String,
    work: Vec<UnitState>,
}

impl Handover for Here<'_, '_> {
    fn saved_work(&mut self, transfer: &str) -> Result<Option<Vec<UnitState>>, ActionError> {
        Ok(
            node::read_json::<SavedWork>(&self.node.paths().private.join("transfer.json"))?
                .filter(|s| s.transfer == transfer)
                .map(|s| s.work),
        )
    }

    fn save_work(&mut self, transfer: &str, work: &[UnitState]) -> Result<(), ActionError> {
        node::write_json(
            &self.node.paths().private.join("transfer.json"),
            &SavedWork {
                transfer: transfer.into(),
                work: work.to_vec(),
            },
        )
    }

    fn forget_work(&mut self) -> Result<(), ActionError> {
        match fs::remove_file(self.node.paths().private.join("transfer.json")) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove the transfer record: {e}").into()),
        }
    }

    fn capture_work(&mut self, sha: &str) -> Result<Vec<UnitState>, ActionError> {
        if !Releases::running(self.node, sha)? {
            // A sleeping release keeps its units as they were: it wakes for the capture.
            self.node.thaw_if_frozen(sha)?;
            if !Releases::running(self.node, sha)? {
                return Ok(Vec::new());
            }
        }
        Releases::capture_work(self.node, sha)
    }

    fn stop_work(&mut self, sha: &str, units: &[String]) -> Result<(), ActionError> {
        Releases::stop_work(self.node, sha, units)
    }

    fn upstream(&mut self, address: Option<&str>) -> Result<(), ActionError> {
        let caddy = crate::executor::roles::caddy::node(self.node.s());
        let id = self.node.id();
        match address {
            Some(address) => {
                let dial = orbit_caddy::Dial::http(Releases::dial_to(self.node, address));
                orbit_caddy::block_on(caddy.record_release(id, dial))??;
            }
            None => {
                orbit_caddy::block_on(caddy.switch_release(id, None))??;
            }
        }
        Ok(())
    }

    fn retire(&mut self, sha: &str) -> Result<(), ActionError> {
        Releases::retire(self.node, sha)
    }

    fn unpin(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.node.name(sha);
        Ok(incus::unpin_address(None, self.node.project_name(), &name)?)
    }

    fn boot(&mut self, sha: &str, pin: Option<&str>) -> Result<String, ActionError> {
        let name = self.node.name(sha);
        let project = self.node.project_name().to_owned();
        if let Some(ip) = pin
            && let Some(other) = incus::pin_address(None, &project, &name, ip)?
        {
            return Err(ActionError::coded(
                "instance.address_changed",
                format_args!("the release reserves {other}, not {ip}"),
            ));
        }
        Releases::resume(self.node, sha)?;
        Ok(super::super::address(&project, &name)?)
    }

    fn ready(&mut self, sha: &str) -> Result<String, ActionError> {
        let r = self
            .ready
            .as_ref()
            .ok_or("this action has no readiness check")?;
        self.node.ready_check_in(
            sha,
            r.application,
            LinkCheck::Verify,
            r.health_path,
            r.routes,
        )
    }

    fn enable(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError> {
        Releases::enable(self.node, sha, units)
    }

    fn restore_work(&mut self, sha: &str, units: &[UnitState]) -> Result<(), ActionError> {
        Releases::restore_work(self.node, sha, units)
    }

    fn drain_runs(&mut self, sha: &str) -> Result<(), ActionError> {
        self.node.drain_schedule_runs(sha)
    }
}

/// [`quiesce_worker`] on the retained live worker `sha` of a split production Instance.
pub(super) fn quiesce_retained_worker(
    node: &mut Node<'_>,
    transfer: &str,
    sha: &str,
    exposed: &[orbit_proto::production::ExposedService],
) -> Result<Vec<UnitState>, ActionError> {
    quiesce_worker(&mut Here { node, ready: None }, transfer, sha, exposed)
}

/// [`restore_worker`] on the retained live worker `sha` of a split production Instance.
pub(super) fn restore_retained_worker(
    node: &mut Node<'_>,
    transfer: &str,
    sha: &str,
) -> Result<Vec<UnitState>, ActionError> {
    restore_worker(&mut Here { node, ready: None }, transfer, sha)
}

/// The stopped live release of a production Instance on the source, with its release lock held while it is exported.
pub struct Drained {
    _lock: Lock,
    pub project: String,
    pub pool: String,
    pub container: String,
    pub volume: String,
    /// The live web release's writable workspace volume (`workspace-<id>-<short sha>`) of a split web transfer.
    pub workspace: Option<String>,
    /// The [`Manifest`], as JSON.
    pub manifest: Vec<u8>,
}

/// Checks that the live release `live` of split production Instance `id` is a web release as split deploys make it:
/// the staging and live workspace volumes are on this node, the release runs no Process or Schedule of its own, and
/// it mounts the live workspace volume at the workspace and the Instance's shared volume at the shared folder, both on
/// `pool`. Answers the workspace volume.
pub(super) fn check_split_web(
    id: u64,
    live: &str,
    pool: &str,
    volumes: &[String],
    record: &Record,
    devices: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
) -> Result<String, ActionError> {
    let workspace = super::split::workspace_volume_name(id, live);
    let refuse = |detail: &str| {
        Err(ActionError::coded(
            "instance.transfer_split_unsupported",
            format_args!("the live release is not a split web release: {detail}"),
        ))
    };
    if !volumes.contains(&super::split::staging_volume_name(id)) {
        return refuse("no staging volume");
    }
    if !volumes.contains(&workspace) {
        return refuse("no live workspace volume");
    }
    if !record.units.is_empty() {
        return refuse("it runs Processes or Schedules");
    }
    let mounts = |device: &str, volume: &str, path: &str| {
        devices.get(device).is_some_and(|d| {
            d.get("type").map(String::as_str) == Some("disk")
                && d.get("pool").map(String::as_str) == Some(pool)
                && d.get("source").map(String::as_str) == Some(volume)
                && d.get("path").map(String::as_str) == Some(path)
        })
    };
    if !mounts(
        super::split::WORKSPACE_DEVICE,
        &workspace,
        super::super::WORKSPACE,
    ) {
        return refuse("it does not mount its workspace volume");
    }
    if !mounts("shared", &node::volume_name(id), node::SHARED) {
        return refuse("it does not mount the shared volume");
    }
    Ok(workspace)
}

/// Refuses a split Instance's release (`split`) unless the transfer names it a split web transfer.
fn split_refusal(split_web: bool, split: bool, detail: &str) -> Result<(), ActionError> {
    if split && !split_web {
        return Err(ActionError::coded(
            "instance.transfer_split_unsupported",
            detail,
        ));
    }
    Ok(())
}

/// Drains and stops the live release of production Instance `id` for transfer `transfer` ([`drain`]). Without
/// `split_web` a split Instance is refused; with it the live release must be a split web release
/// ([`check_split_web`]), and its workspace volume goes with the export.
pub fn drain_live(
    ctx: &Context,
    id: u64,
    transfer: &str,
    split_web: bool,
) -> Result<Drained, ActionError> {
    let s = &ctx.roles;
    if !Paths::new(s, id).private.is_dir() {
        return Err(ActionError::coded(
            "instance.lifecycle_conflict",
            "the Instance has no release on this node",
        ));
    }
    let project = node::project(s);
    let pool = instances::pool(s, node::FLAVOR);
    // A split production Instance keeps its staged workspace on a volume of its own: only a split web transfer
    // moves it.
    let volumes = Local::default()
        .volume_names(&project, &pool, Instant::now() + Duration::from_secs(60))
        .map_err(incus::incus_error)?;
    split_refusal(
        split_web,
        volumes.contains(&super::split::staging_volume_name(id)),
        "the Instance runs on a separate worker node",
    )?;
    let mut node = Node::new(ctx, id, None)?;
    let lock = node.lock()?;
    let live = Releases::inventory(&mut node)?.live.ok_or_else(|| {
        ActionError::coded(
            "instance.lifecycle_conflict",
            "the Instance has no live release",
        )
    })?;
    if Releases::live_link(&mut node)?.as_deref() != Some(short(&live)) {
        return Err(ActionError::coded(
            "deployment.selection_invalid",
            "the node's live link changed",
        ));
    }
    let record = Releases::record(&mut node, &live)?.ok_or_else(|| {
        ActionError::coded(
            "deployment.selection_invalid",
            "the live release has no record",
        )
    })?;
    split_refusal(
        split_web,
        !record.exposed_services.is_empty(),
        "the live release is a split worker release",
    )?;
    let container = node.name(&live);
    let workspace = if split_web {
        let devices = incus::read(&project, &container)?
            .ok_or_else(|| {
                ActionError::coded("deployment.selection_invalid", "the live release is gone")
            })?
            .expanded_devices;
        let workspace = check_split_web(id, &live, &pool, &volumes, &record, &devices)?;
        // The container's own identity names the live commit and the recorded artifact.
        if Releases::artifact(&mut node, &live)? != record.artifact {
            return Err(ActionError::coded(
                "deployment.selection_invalid",
                "the live release carries another artifact than its record",
            ));
        }
        Some(workspace)
    } else {
        None
    };
    drain(
        &mut Here {
            node: &mut node,
            ready: None,
        },
        transfer,
        &live,
    )?;
    let manifest = serde_json::to_vec(&Manifest {
        instance_id: id,
        live,
        record,
        split_web,
    })
    .map_err(|e| e.to_string())?;
    Ok(Drained {
        _lock: lock,
        project,
        pool,
        container,
        volume: node::volume_name(id),
        workspace,
        manifest,
    })
}

/// Params of a production `instance.transfer_import`. The `.env` content is a secret: it never reaches a log, a
/// progress report, an error or the journal.
#[derive(Debug, Deserialize)]
pub struct StageParams {
    pub instance_id: u64,
    pub transfer: String,
    pub sha256: String,
    pub bytes: u64,
    /// The Gateway's ticket for the source's export.
    pub ticket: String,
    /// The live commit the Gateway records; the export must carry it.
    pub commit: String,
    /// The live release's artifact digest the Gateway records; the release must carry it.
    pub artifact: String,
    pub application: String,
    pub web: Web,
    pub routes: Vec<RouteSpec>,
    pub health_path: String,
    /// The `.env` the Gateway rendered for this node. A secret.
    pub environment: String,
    #[serde(default)]
    pub processes: Vec<Value>,
    #[serde(default)]
    pub schedules: Vec<orbit_proto::ScheduleDefinition>,
    pub access: super::super::attach::Access,
    /// The live release is the web release of a split Instance: its workspace volume comes too, and this node gets
    /// only the web server. Its worker stays on its own node.
    #[serde(default)]
    pub split_web: bool,
}

impl StageParams {
    /// Every value is checked before any work.
    pub fn check(&self) -> Result<(), ActionError> {
        if !is_commit(&self.commit) {
            return Err("params.commit must be a full commit id".into());
        }
        if !self.artifact.starts_with("sha256:") || self.artifact.len() != 71 {
            return Err("params.artifact must be a sha256: digest".into());
        }
        if !in_workspace(&self.application)
            || !self.web.root.as_deref().is_some_and(in_workspace)
            || !in_workspace(&self.web.application)
        {
            return Err("params.application and params.web must be inside the workspace".into());
        }
        if self.health_path != orbit_proto::production::HEALTH_PATH {
            return Err("params.health_path must be /up".into());
        }
        if self.split_web && (!self.processes.is_empty() || !self.schedules.is_empty()) {
            return Err(
                "params.processes and params.schedules must be empty: a split web release runs no work".into(),
            );
        }
        check_routes(&self.routes)
    }
}

/// What the destination installs into an imported release.
pub trait Install {
    /// This node's `.env`, trusted proxies and web server configuration.
    fn web(&mut self) -> Result<(), ActionError>;
    /// This node's Process units and Schedule timers. Answers the units.
    fn worker(&mut self) -> Result<Vec<Unit>, ActionError>;
    fn restart_web(&mut self) -> Result<(), ActionError>;
}

/// Installs the destination's files: always the web server, and the Processes and Schedules only when the release is
/// not a split web release, whose worker stays on its own node. Answers the units to start.
pub fn install_destination(
    i: &mut impl Install,
    split_web: bool,
) -> Result<Vec<Unit>, ActionError> {
    i.web()?;
    let units = if split_web { Vec::new() } else { i.worker()? };
    i.restart_web()?;
    Ok(units)
}

/// [`Install`] into release container `container` on this node.
struct Destination<'h, 'n, 'a, 'p> {
    here: &'h mut Here<'n, 'a>,
    container: &'p str,
    project: &'p str,
    web_unit: &'p str,
    p: &'p StageParams,
}

impl Install for Destination<'_, '_, '_, '_> {
    fn web(&mut self) -> Result<(), ActionError> {
        self.here.node.install_web_in(
            self.container,
            &self.p.access,
            &self.p.application,
            &self.p.environment,
            &self.p.web,
        )
    }

    fn worker(&mut self) -> Result<Vec<Unit>, ActionError> {
        self.here.node.install_worker_in(
            self.container,
            &self.p.access,
            &self.p.application,
            &self.p.environment,
            &self.p.processes,
            &self.p.schedules,
        )
    }

    fn restart_web(&mut self) -> Result<(), ActionError> {
        exec(
            self.project,
            self.container,
            120,
            &["systemctl", "restart", "--", self.web_unit],
        )?;
        Ok(())
    }
}

fn check_routes(routes: &[RouteSpec]) -> Result<(), ActionError> {
    if routes.is_empty()
        || routes.iter().any(|r| {
            !orbit_caddy::site::valid_domain(&r.domain)
                || !matches!(r.publication.as_str(), "private" | "public")
        })
    {
        return Err("params.routes must name at least one domain, private or public".into());
    }
    Ok(())
}

/// Whether anything of production Instance `id` is on this node: its folder, its shared volume or its live release
/// container `name`.
pub fn present(ctx: &Context, id: u64, name: &str) -> Result<bool, ActionError> {
    let s = &ctx.roles;
    if Paths::new(s, id).root.exists() {
        return Ok(true);
    }
    let project = node::project(s);
    if incus::exists(&project, name)? {
        return Ok(true);
    }
    let volumes = Local::default()
        .volume_names(
            &project,
            &instances::pool(s, node::FLAVOR),
            Instant::now() + Duration::from_secs(60),
        )
        .map_err(incus::incus_error)?;
    let workspace = format!("workspace-{id}-");
    Ok(volumes
        .iter()
        .any(|v| *v == node::volume_name(id) || v.starts_with(&workspace)))
}

/// The live release container of production Instance `id` at `commit`.
pub fn release_container(id: u64, commit: &str) -> String {
    node::release_name(id, commit)
}

/// The releases project.
pub fn release_project(ctx: &Context) -> String {
    node::project(&ctx.roles)
}

/// Removes what an import of production Instance `id` made on this node: its upstream, release containers, own ACL,
/// shared volume and folder ([`node::destroy`]).
pub fn discard(ctx: &Context, id: u64) -> Result<(), ActionError> {
    node::destroy(&ctx.roles, id).map(drop)
}

/// One part of an export: its size and its bytes.
pub struct Part<R> {
    pub size: u64,
    pub content: R,
}

/// Imports the shared volume, a split web release's workspace volume and the live release of `p` on this node, writes
/// its release state, checks its artifact and starts it ([`bring_up`]). Answers `{container, address, artifact}`. On
/// failure the caller discards what it made.
pub fn stage<R: Read>(
    ctx: &Context,
    p: &StageParams,
    shared: Part<R>,
    workspace: Option<Part<R>>,
    release: Part<R>,
    record: &Record,
) -> Result<Value, ActionError> {
    if p.split_web != workspace.is_some() {
        return Err(ActionError::coded(
            "instance.transfer_archive_mismatch",
            "the export's workspace volume does not match the transfer's shape",
        ));
    }
    let s = &ctx.roles;
    let id = p.instance_id;
    let project = node::project(s);
    let pool = instances::pool(s, node::FLAVOR);
    let container = node::release_name(id, &p.commit);
    let volume = node::volume_name(id);
    // The release's NIC names the Instance's own ACL: it exists before the import.
    super::super::attach::own_acl(s, id, &std::collections::BTreeSet::new())?;
    let incus = orbit_incus::NodeSystem::new(
        orbit_incus::DEFAULT_SOCKET,
        Instant::now() + Duration::from_secs(IMPORT_SECONDS),
    );
    incus
        .import_volume_backup(
            &BackupTarget {
                project: &project,
                name: &volume,
                pool: &pool,
            },
            shared.content,
            shared.size,
        )
        .map_err(incus::incus_error)?;
    // The release's disk devices name the volumes it mounts: they exist before the release is imported.
    let workspace_volume = super::split::workspace_volume_name(id, &p.commit);
    if let Some(workspace) = workspace {
        incus
            .import_volume_backup(
                &BackupTarget {
                    project: &project,
                    name: &workspace_volume,
                    pool: &pool,
                },
                workspace.content,
                workspace.size,
            )
            .map_err(incus::incus_error)?;
    }
    incus
        .import_backup_from(
            &BackupTarget {
                project: &project,
                name: &container,
                pool: &pool,
            },
            release.content,
            release.size,
        )
        .map_err(incus::incus_error)?;
    if p.split_web {
        // The web release mounts its own writable workspace and the shared volume, as on the source.
        super::split::ensure_disk_device(
            &project,
            &container,
            super::split::WORKSPACE_DEVICE,
            &pool,
            &workspace_volume,
            super::super::WORKSPACE,
        )?;
        node::attach_shared(None, &project, &container, &pool, &volume)?;
    }
    let mut node = Node::new(ctx, id, None)?;
    let _lock = node.lock()?;
    Releases::save_record(&mut node, &p.commit, record)?;
    Releases::save_inventory(
        &mut node,
        &super::flow::Inventory {
            live: Some(p.commit.clone()),
            old: None,
        },
    )?;
    node.set_live_link(Some(short(&p.commit)))?;
    if Releases::artifact(&mut node, &p.commit)? != p.artifact {
        return Err(ActionError::coded(
            "instance.transfer_archive_mismatch",
            "the imported release carries another artifact",
        ));
    }
    Releases::set_autostart(&mut node, &p.commit, false)?;
    let web_unit = node.web_unit();
    let mut here = Here {
        node: &mut node,
        ready: Some(Readiness {
            application: &p.application,
            health_path: &p.health_path,
            routes: &p.routes,
        }),
    };
    let address = bring_up(&mut here, &p.commit, |h| {
        // This node's `.env`, trusted proxies and units: the export named the source's.
        install_destination(
            &mut Destination {
                here: h,
                container: &container,
                project: &project,
                web_unit: &web_unit,
                p,
            },
            p.split_web,
        )
    })?;
    Ok(json!({"container": container, "address": address, "artifact": p.artifact}))
}

/// Params of a production `instance.transfer_restore`.
#[derive(Debug, Deserialize)]
pub struct RestoreParams {
    pub instance_id: u64,
    pub transfer: String,
    /// The address the Gateway records for the live release; the export dropped its reservation.
    pub address: String,
    pub application: String,
    pub routes: Vec<RouteSpec>,
    pub health_path: String,
}

/// Starts the source's live release again ([`restore`]). Answers `{container, address}`.
pub fn restore_live(ctx: &Context, p: &RestoreParams) -> Result<Value, ActionError> {
    if p.address.parse::<std::net::Ipv4Addr>().is_err() {
        return Err("params.address must be an IPv4 address".into());
    }
    if !in_workspace(&p.application) || p.health_path != orbit_proto::production::HEALTH_PATH {
        return Err("params.application and params.health_path are not valid".into());
    }
    check_routes(&p.routes)?;
    if !Paths::new(&ctx.roles, p.instance_id).private.is_dir() {
        return Err(ActionError::coded(
            "deployment.selection_invalid",
            "the Instance has no release on this node",
        ));
    }
    let mut node = Node::new(ctx, p.instance_id, None)?;
    let _lock = node.lock()?;
    let live = Releases::inventory(&mut node)?.live.ok_or_else(|| {
        ActionError::coded(
            "deployment.selection_invalid",
            "the Instance has no live release",
        )
    })?;
    let container = node.name(&live);
    let address = restore(
        &mut Here {
            node: &mut node,
            ready: Some(Readiness {
                application: &p.application,
                health_path: &p.health_path,
                routes: &p.routes,
            }),
        },
        &p.transfer,
        &live,
        &p.address,
    )?;
    Ok(json!({"container": container, "address": address}))
}

#[cfg(test)]
mod tests {
    use super::super::super::parse;
    use super::*;
    use std::cell::RefCell;

    /// A release in memory that logs each step.
    #[derive(Default)]
    struct Fake {
        log: RefCell<Vec<String>>,
        saved: Option<(String, Vec<UnitState>)>,
        running: Vec<UnitState>,
        address: String,
        fail: Option<&'static str>,
    }

    impl Fake {
        fn step(&mut self, name: impl Into<String>) -> Result<(), ActionError> {
            let name = name.into();
            self.log.borrow_mut().push(name.clone());
            if self.fail.is_some_and(|f| name.starts_with(f)) {
                return Err(ActionError::coded("test.failed", name));
            }
            Ok(())
        }
    }

    impl Handover for Fake {
        fn saved_work(&mut self, transfer: &str) -> Result<Option<Vec<UnitState>>, ActionError> {
            Ok(self
                .saved
                .as_ref()
                .filter(|(t, _)| t == transfer)
                .map(|(_, w)| w.clone()))
        }
        fn save_work(&mut self, transfer: &str, work: &[UnitState]) -> Result<(), ActionError> {
            self.step("save")?;
            self.saved = Some((transfer.into(), work.to_vec()));
            Ok(())
        }
        fn forget_work(&mut self) -> Result<(), ActionError> {
            self.saved = None;
            self.step("forget")
        }
        fn capture_work(&mut self, _: &str) -> Result<Vec<UnitState>, ActionError> {
            self.step("capture")?;
            Ok(self.running.clone())
        }
        fn stop_work(&mut self, _: &str, units: &[String]) -> Result<(), ActionError> {
            self.step(format!("stop {}", units.join(",")))?;
            for u in self.running.iter_mut().filter(|u| units.contains(&u.name)) {
                u.active = false;
                u.enabled = false;
            }
            Ok(())
        }
        fn drain_runs(&mut self, _: &str) -> Result<(), ActionError> {
            self.step("runs")
        }
        fn upstream(&mut self, address: Option<&str>) -> Result<(), ActionError> {
            self.step(format!("upstream {}", address.unwrap_or("none")))
        }
        fn retire(&mut self, _: &str) -> Result<(), ActionError> {
            self.step("retire")
        }
        fn unpin(&mut self, _: &str) -> Result<(), ActionError> {
            self.step("unpin")
        }
        fn boot(&mut self, _: &str, pin: Option<&str>) -> Result<String, ActionError> {
            self.step(format!("boot {}", pin.unwrap_or("-")))?;
            Ok(self.address.clone())
        }
        fn ready(&mut self, _: &str) -> Result<String, ActionError> {
            self.step("ready")?;
            Ok(self.address.clone())
        }
        fn enable(&mut self, _: &str, units: &[Unit]) -> Result<(), ActionError> {
            let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
            self.step(format!("enable {}", names.join(",")))
        }
        fn restore_work(&mut self, _: &str, units: &[UnitState]) -> Result<(), ActionError> {
            let names: Vec<String> = units
                .iter()
                .map(|u| format!("{}:{}{}", u.name, u.active as u8, u.enabled as u8))
                .collect();
            self.step(format!("restore {}", names.join(",")))
        }
    }

    fn work() -> Vec<UnitState> {
        vec![
            UnitState {
                name: "orbit-process-1-queue.service".into(),
                active: true,
                enabled: true,
            },
            UnitState {
                name: "orbit-schedule-2.timer".into(),
                active: true,
                enabled: true,
            },
            UnitState {
                name: "orbit-process-3-idle.service".into(),
                active: false,
                enabled: false,
            },
        ]
    }

    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    /// The source drains its work before the upstream goes to 503, stops the release and drops its address; a
    /// redelivered export keeps the work the first drain recorded, so a restore after it starts what really ran.
    #[test]
    fn the_drain_stops_work_before_the_route_and_records_it_once() {
        let mut m = Fake {
            running: work(),
            ..Fake::default()
        };
        drain(&mut m, "op-transfer-1", SHA).unwrap();
        assert_eq!(
            m.log.take(),
            [
                "capture",
                "save",
                "stop orbit-process-1-queue.service,orbit-schedule-2.timer,orbit-process-3-idle.service",
                "upstream none",
                "retire",
                "unpin",
            ]
        );
        drain(&mut m, "op-transfer-1", SHA).unwrap();
        assert_eq!(
            m.log.borrow()[0],
            "stop orbit-process-1-queue.service,orbit-schedule-2.timer,orbit-process-3-idle.service"
        );
        assert_eq!(m.saved.as_ref().unwrap().1, work());
        // Another transfer records afresh.
        m.log.take();
        drain(&mut m, "op-transfer-2", SHA).unwrap();
        assert_eq!(m.log.borrow()[0], "capture");
    }

    /// A drain that fails part way leaves the upstream as it was when the stop of the work fails.
    #[test]
    fn a_failed_stop_leaves_the_route_serving() {
        let mut m = Fake {
            running: work(),
            fail: Some("stop"),
            ..Fake::default()
        };
        assert!(drain(&mut m, "op-transfer-1", SHA).is_err());
        assert!(!m.log.borrow().iter().any(|s| s.starts_with("upstream")));
    }

    /// The restore reserves the recorded address before the boot, checks readiness before the upstream moves back,
    /// then restarts exactly the work the drain recorded and forgets it.
    #[test]
    fn the_restore_serves_the_source_again_with_the_work_it_had() {
        let mut m = Fake {
            running: work(),
            address: "10.253.0.30".into(),
            ..Fake::default()
        };
        drain(&mut m, "op-transfer-1", SHA).unwrap();
        m.log.take();
        assert_eq!(
            restore(&mut m, "op-transfer-1", SHA, "10.253.0.30").unwrap(),
            "10.253.0.30"
        );
        assert_eq!(
            m.log.take(),
            [
                "boot 10.253.0.30",
                "ready",
                "upstream 10.253.0.30",
                "enable ",
                "restore orbit-process-1-queue.service:11,orbit-schedule-2.timer:11,orbit-process-3-idle.service:00",
                "forget",
            ]
        );
        assert!(m.saved.is_none());
    }

    /// A release that comes up at another address is refused before readiness and before the upstream moves.
    #[test]
    fn the_restore_refuses_another_address() {
        let mut m = Fake {
            address: "10.253.0.31".into(),
            ..Fake::default()
        };
        let err = restore(&mut m, "op-transfer-1", SHA, "10.253.0.30").unwrap_err();
        assert_eq!(err.code(), "instance.address_changed");
        assert_eq!(m.log.take(), ["boot 10.253.0.30"]);
        // A failed readiness check leaves the upstream at 503.
        let mut m = Fake {
            address: "10.253.0.30".into(),
            fail: Some("ready"),
            ..Fake::default()
        };
        assert!(restore(&mut m, "op-transfer-1", SHA, "10.253.0.30").is_err());
        assert!(!m.log.borrow().iter().any(|s| s.starts_with("upstream")));
    }

    /// The destination installs its own files after the boot and records the upstream only once the release is
    /// ready; the work starts last.
    #[test]
    fn the_destination_records_the_upstream_only_after_readiness() {
        let mut m = Fake {
            address: "10.253.2.40".into(),
            ..Fake::default()
        };
        let ip = bring_up(&mut m, SHA, |m| {
            m.step("install")?;
            Ok(vec![Unit {
                name: "orbit-process-1-queue.service".into(),
                running: true,
            }])
        })
        .unwrap();
        assert_eq!(ip, "10.253.2.40");
        assert_eq!(
            m.log.take(),
            [
                "boot -",
                "install",
                "ready",
                "upstream 10.253.2.40",
                "enable orbit-process-1-queue.service",
            ]
        );
        let mut m = Fake {
            address: "10.253.2.40".into(),
            fail: Some("ready"),
            ..Fake::default()
        };
        let err = bring_up(&mut m, SHA, |_| Ok(Vec::new())).unwrap_err();
        assert_eq!(err.code(), "test.failed");
        assert!(!m.log.borrow().iter().any(|s| s.starts_with("upstream")));
    }

    fn record() -> Record {
        Record {
            artifact: format!("sha256:{}", "b".repeat(64)),
            units: Vec::new(),
            build_bytes: 7,
            exposed_services: Vec::new(),
        }
    }

    #[test]
    fn the_manifest_must_name_the_recorded_release() {
        let m = Manifest {
            instance_id: 4,
            live: SHA.into(),
            record: record(),
            split_web: false,
        };
        let artifact = record().artifact;
        m.check(4, SHA, &artifact, false).unwrap();
        for (id, commit, artifact, split_web) in [
            (5, SHA, artifact.as_str(), false),
            (4, "c".repeat(40).as_str(), artifact.as_str(), false),
            (4, SHA, "sha256:00", false),
            (4, SHA, artifact.as_str(), true),
        ] {
            let err = m.check(id, commit, artifact, split_web).unwrap_err();
            assert_eq!(err.code(), "instance.transfer_archive_mismatch");
        }
        let text = serde_json::to_vec(&m).unwrap();
        // A single-node manifest keeps its earlier shape.
        assert!(!String::from_utf8_lossy(&text).contains("split_web"));
        let round: Manifest = serde_json::from_slice(&text).unwrap();
        assert_eq!(round, m);
        let split = Manifest {
            split_web: true,
            ..m
        };
        split.check(4, SHA, &artifact, true).unwrap();
        assert!(split.check(4, SHA, &artifact, false).is_err());
    }

    fn stage_params() -> Value {
        json!({
            "flavor": "production", "instance_id": 4, "transfer": "op-transfer-1", "sha256": "a".repeat(64),
            "bytes": 10, "ticket": "t", "commit": SHA, "artifact": format!("sha256:{}", "b".repeat(64)),
            "application": "/srv/workspace", "web": {"root": "/srv/workspace/public", "application": "/srv/workspace"},
            "routes": [{"domain": "shop.orbit", "publication": "public"}], "health_path": "/up",
            "environment": "APP_KEY=x\n", "processes": [], "schedules": [], "access": {},
        })
    }

    #[test]
    fn stage_params_are_checked_before_any_work() {
        let ok: StageParams = parse(&stage_params()).unwrap();
        ok.check().unwrap();
        for (key, bad) in [
            ("commit", json!("abc")),
            ("artifact", json!("md5:x")),
            ("application", json!("/etc")),
            ("health_path", json!("/")),
            ("routes", json!([])),
        ] {
            let mut p = stage_params();
            p[key] = bad;
            let parsed: StageParams = parse(&p).unwrap();
            assert!(parsed.check().is_err(), "{key}");
        }
        // The destination's `.env` and the attachments' access are required.
        for key in ["environment", "access", "artifact"] {
            let mut p = stage_params();
            p.as_object_mut().unwrap().remove(key);
            assert!(parse::<StageParams>(&p).is_err(), "{key}");
        }
    }

    /// A split web import installs no Process or Schedule: its params must carry none.
    #[test]
    fn split_web_stage_params_carry_no_work() {
        let mut p = stage_params();
        p["split_web"] = json!(true);
        parse::<StageParams>(&p).unwrap().check().unwrap();
        for (key, work) in [
            (
                "processes",
                json!([{"name": "queue", "command": "php artisan queue:work"}]),
            ),
            (
                "schedules",
                json!([{"schedule_id": "3", "working_directory": "/srv/workspace", "calendar": "*:0/5",
                    "command": "php artisan inspire", "timeout_seconds": 60, "desired": "enabled"}]),
            ),
        ] {
            let mut bad = p.clone();
            bad[key] = work;
            let parsed: StageParams = parse(&bad).unwrap();
            assert!(parsed.check().is_err(), "{key}");
        }
        // Absent means a single-node transfer.
        let parsed: StageParams = parse(&stage_params()).unwrap();
        assert!(!parsed.split_web);
    }

    #[derive(Default)]
    struct Installs {
        log: Vec<&'static str>,
    }

    impl Install for Installs {
        fn web(&mut self) -> Result<(), ActionError> {
            self.log.push("web");
            Ok(())
        }
        fn worker(&mut self) -> Result<Vec<Unit>, ActionError> {
            self.log.push("worker");
            Ok(vec![
                Unit {
                    name: "orbit-process-1-queue.service".into(),
                    running: true,
                },
                Unit {
                    name: "orbit-schedule-2.timer".into(),
                    running: true,
                },
            ])
        }
        fn restart_web(&mut self) -> Result<(), ActionError> {
            self.log.push("restart");
            Ok(())
        }
    }

    /// A split web destination gets the web server only: no Process unit or Schedule timer is installed or started.
    /// A single-node destination still gets its work.
    #[test]
    fn a_split_web_destination_installs_only_the_web_server() {
        let mut i = Installs::default();
        let units = install_destination(&mut i, true).unwrap();
        assert!(units.is_empty());
        assert_eq!(i.log, ["web", "restart"]);
        let mut m = Fake {
            address: "10.253.2.40".into(),
            ..Fake::default()
        };
        bring_up(&mut m, SHA, |_| {
            install_destination(&mut Installs::default(), true)
        })
        .unwrap();
        assert!(
            m.log.borrow().contains(&"enable ".to_owned()),
            "{:?}",
            m.log
        );

        let mut i = Installs::default();
        let units = install_destination(&mut i, false).unwrap();
        assert_eq!(units.len(), 2);
        assert_eq!(i.log, ["web", "worker", "restart"]);
    }

    /// Without `split_web` both split refusals stay; with it they are lifted.
    #[test]
    fn split_releases_are_refused_without_split_web() {
        for detail in [
            "the Instance runs on a separate worker node",
            "the live release is a split worker release",
        ] {
            let err = split_refusal(false, true, detail).unwrap_err();
            assert_eq!(err.code(), "instance.transfer_split_unsupported");
            assert!(err.message().ends_with(detail), "{err}");
            split_refusal(true, true, detail).unwrap();
            split_refusal(false, false, detail).unwrap();
        }
    }

    fn web_devices(
        workspace: &str,
        shared: &str,
    ) -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> {
        let disk = |source: &str, path: &str| {
            [
                ("type", "disk"),
                ("pool", "local"),
                ("source", source),
                ("path", path),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
        };
        [
            ("workspace".to_owned(), disk(workspace, "/srv/workspace")),
            ("shared".to_owned(), disk(shared, "/srv/shared")),
        ]
        .into_iter()
        .collect()
    }

    /// A split web export checks the release's volumes, its mounts and that it runs no work before anything stops.
    #[test]
    fn the_split_web_topology_is_checked_before_the_drain() {
        let workspace = "workspace-4-aaaaaaaaaaaa";
        let volumes: Vec<String> = ["workspace-stage-4", workspace, "instance-4-shared"]
            .map(String::from)
            .to_vec();
        let devices = web_devices(workspace, "instance-4-shared");
        assert_eq!(
            check_split_web(4, SHA, "local", &volumes, &record(), &devices).unwrap(),
            workspace
        );
        let worker_record = Record {
            units: vec![Unit {
                name: "orbit-process-1-queue.service".into(),
                running: true,
            }],
            ..record()
        };
        let other_workspace = web_devices("workspace-4-cccccccccccc", "instance-4-shared");
        let other_shared = web_devices(workspace, "instance-5-shared");
        let no_stage: Vec<String> = volumes[1..].to_vec();
        let no_workspace: Vec<String> = vec![volumes[0].clone(), volumes[2].clone()];
        for (volumes, record, devices, pool) in [
            (&no_stage, &record(), &devices, "local"),
            (&no_workspace, &record(), &devices, "local"),
            (&volumes, &worker_record, &devices, "local"),
            (&volumes, &record(), &other_workspace, "local"),
            (&volumes, &record(), &other_shared, "local"),
            (&volumes, &record(), &devices, "other"),
        ] {
            let err = check_split_web(4, SHA, pool, volumes, record, devices).unwrap_err();
            assert_eq!(err.code(), "instance.transfer_split_unsupported");
        }
    }

    fn worker_work() -> Vec<UnitState> {
        let mut work = work();
        work.push(UnitState {
            name: "orbit-process-4-ssr.service".into(),
            active: true,
            enabled: true,
        });
        work
    }

    fn ssr() -> Vec<orbit_proto::production::ExposedService> {
        vec![orbit_proto::production::ExposedService {
            kind: orbit_proto::production::ExposedServiceKind::Ssr,
            unit_name: "orbit-process-4-ssr.service".into(),
            listen_ip: std::net::Ipv4Addr::new(10, 44, 0, 10),
            host_port: 20_084,
            container_port: 13_714,
            web_peer_ip: Some(std::net::Ipv4Addr::new(10, 44, 0, 12)),
        }]
    }

    /// The retained worker records its work once per transfer: a repeated drain stops again but never records the
    /// units it already stopped. The exposed SSR keeps serving, and Schedule runs are drained after the timers stop.
    #[test]
    fn the_worker_quiesce_records_its_work_once_per_transfer() {
        let mut m = Fake {
            running: worker_work(),
            ..Fake::default()
        };
        let work = quiesce_worker(&mut m, "op-transfer-1", SHA, &ssr()).unwrap();
        assert_eq!(work, worker_work());
        assert_eq!(
            m.log.take(),
            [
                "capture",
                "save",
                "stop orbit-process-1-queue.service,orbit-schedule-2.timer,orbit-process-3-idle.service",
                "runs",
            ]
        );
        assert!(
            m.running
                .iter()
                .any(|u| u.name == "orbit-process-4-ssr.service" && u.active)
        );
        // The retry finds the units stopped; the record keeps what ran before the first drain.
        let again = quiesce_worker(&mut m, "op-transfer-1", SHA, &ssr()).unwrap();
        assert_eq!(again, worker_work());
        assert_eq!(
            m.log.take(),
            [
                "stop orbit-process-1-queue.service,orbit-schedule-2.timer,orbit-process-3-idle.service",
                "runs",
            ]
        );
        assert_eq!(m.saved.as_ref().unwrap().1, worker_work());
        // A drain whose Schedule runs outlast the wait fails with the record kept for the retry.
        let mut m = Fake {
            running: worker_work(),
            fail: Some("runs"),
            ..Fake::default()
        };
        assert!(quiesce_worker(&mut m, "op-transfer-1", SHA, &ssr()).is_err());
        assert_eq!(m.saved.as_ref().unwrap().1, worker_work());
    }

    /// The restore restarts only what was enabled or running before the quiesce, once; another transfer's restore
    /// leaves the record alone.
    #[test]
    fn the_worker_restore_restarts_what_ran_once() {
        let mut m = Fake {
            running: worker_work(),
            ..Fake::default()
        };
        quiesce_worker(&mut m, "op-transfer-1", SHA, &ssr()).unwrap();
        quiesce_worker(&mut m, "op-transfer-1", SHA, &ssr()).unwrap();
        m.log.take();
        assert!(
            restore_worker(&mut m, "op-transfer-2", SHA)
                .unwrap()
                .is_empty()
        );
        assert!(m.log.take().is_empty());
        assert!(m.saved.is_some());
        let restored = restore_worker(&mut m, "op-transfer-1", SHA).unwrap();
        assert_eq!(restored.len(), 3);
        assert!(
            !restored
                .iter()
                .any(|u| u.name == "orbit-process-3-idle.service")
        );
        assert_eq!(
            m.log.take(),
            [
                "restore orbit-process-1-queue.service:11,orbit-schedule-2.timer:11,orbit-process-4-ssr.service:11",
                "forget",
            ]
        );
        assert!(
            restore_worker(&mut m, "op-transfer-1", SHA)
                .unwrap()
                .is_empty()
        );
        assert!(m.log.take().is_empty());
    }

    #[test]
    fn restore_params_are_checked_before_any_work() {
        let ctx = crate::executor::tests::ctx();
        let base = json!({"instance_id": 4, "transfer": "op-transfer-1", "address": "10.253.0.30",
            "application": "/srv/workspace", "routes": [{"domain": "shop.orbit", "publication": "public"}],
            "health_path": "/up"});
        for (key, bad) in [
            ("address", json!("nowhere")),
            ("application", json!("/etc")),
            ("routes", json!([])),
        ] {
            let mut p = base.clone();
            p[key] = bad;
            let parsed: RestoreParams = parse(&p).unwrap();
            assert!(restore_live(&ctx, &parsed).is_err(), "{key}");
        }
        // Without a release folder on this node nothing is touched.
        let parsed: RestoreParams = parse(&base).unwrap();
        let err = restore_live(&ctx, &parsed).unwrap_err();
        assert_eq!(err.code(), "deployment.selection_invalid");
    }
}
