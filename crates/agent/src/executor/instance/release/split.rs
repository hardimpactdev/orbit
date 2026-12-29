//! Split worker/web production release actions (`instance.split_worker_prepare`,
//! `instance.split_web_deploy`, `instance.split_worker_cutover`).
//!
//! In a split production Instance, `worker_node` runs builds, Processes, Schedules, and any
//! internal LAN-bridged services (Inertia SSR / Nightwatch) without FrankenPHP, while the paired
//! web node (`instance.node`) runs slim FrankenPHP containers backed by local Btrfs CoW workspace
//! volumes cloned from snapshots incrementally pushed over Incus `:8444`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use orbit_incus::{
    DeviceRequest, Local, PeerTls, State, VolumeCopyScope, VolumePushRefresh, VolumeRequest,
};
use orbit_proto::ActionError;
use orbit_proto::production::{
    ExposedService, ExposedServiceKind, SettleGrants, SplitCutoverPhase, SplitPushTarget,
    SplitWebAction,
};
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::super::Context;
use super::super::super::firewall::grants::{self, End, Tuple};
use super::super::super::roles::{Settings, instances};
use super::super::phases::{Outcome, Phases, Step};
use super::super::render::Web;
use super::super::{
    AGENT_UID, APP_GID, WORKSPACE, as_agent, attach, create_from_image, exec, incus,
    own_machine_id, parse, peer, pull_file, push_file, start_container, valid_branch, wait_active,
};
use super::flow::{
    Inventory, Record, Releases as _, Unit, UnitState, production_step_digest, short,
};
use super::node::{
    FLAVOR, KEY, LinkCheck, Node, ORBIT_RELEASE_STAMP_FILE, Paths, StepMount, attach_shared,
    delete_container, ensure_volume, format_release_stamp, probe_public_rounds,
};
use super::{RouteSpec, is_commit, valid_shared};

/// In-place mtime+size-preserving Python workspace sync fallback used inside `prepare-instance-<id>`
/// when `rsync` is not installed in the container image. Skips unchanged regular files so Btrfs
/// keeps shared extents across incremental `btrfs send -p` snapshots, and creates new files in place
/// so `/mnt/orbit-stage`'s default POSIX ACL (`d:g:www-data:rwX`) propagates automatically.
const STAGE_SYNC_PYTHON: &str = r#"import fnmatch, os, shutil, stat, sys

src_root = os.path.abspath(sys.argv[1])
dst_root = os.path.abspath(sys.argv[2])
raw_excludes = [a[len("--exclude="):] for a in sys.argv[3:] if a.startswith("--exclude=")]

def is_excluded(rel_posix):
    parts = rel_posix.split("/")
    for pat in raw_excludes:
        if pat.startswith("/"):
            anchored = pat[1:]
            if fnmatch.fnmatchcase(rel_posix, anchored):
                return True
        else:
            if any(fnmatch.fnmatchcase(part, pat) for part in parts) or fnmatch.fnmatchcase(rel_posix, pat):
                return True
    return False

def remove_path(path):
    st = os.lstat(path)
    if stat.S_ISDIR(st.st_mode) and not stat.S_ISLNK(st.st_mode):
        shutil.rmtree(path)
    else:
        os.unlink(path)

def sync_dir(rel_dir):
    src_dir = src_root if not rel_dir else os.path.join(src_root, rel_dir)
    dst_dir = dst_root if not rel_dir else os.path.join(dst_root, rel_dir)
    os.makedirs(dst_dir, exist_ok=True)

    src_entries = {}
    for entry in os.scandir(src_dir):
        rel = entry.name if not rel_dir else f"{rel_dir}/{entry.name}"
        if is_excluded(rel):
            continue
        src_entries[entry.name] = (entry.path, rel)

    for entry in list(os.scandir(dst_dir)):
        if entry.name not in src_entries:
            remove_path(entry.path)

    for name, (src_path, rel) in src_entries.items():
        dst_path = os.path.join(dst_dir, name)
        src_st = os.lstat(src_path)
        src_mode = src_st.st_mode

        if stat.S_ISLNK(src_mode):
            target = os.readlink(src_path)
            if os.path.lexists(dst_path):
                dst_st = os.lstat(dst_path)
                if stat.S_ISLNK(dst_st.st_mode) and os.readlink(dst_path) == target:
                    continue
                remove_path(dst_path)
            os.symlink(target, dst_path)
        elif stat.S_ISDIR(src_mode):
            if os.path.lexists(dst_path):
                dst_st = os.lstat(dst_path)
                if not stat.S_ISDIR(dst_st.st_mode) or stat.S_ISLNK(dst_st.st_mode):
                    remove_path(dst_path)
            sync_dir(rel)
        elif stat.S_ISREG(src_mode):
            if os.path.lexists(dst_path):
                dst_st = os.lstat(dst_path)
                if (
                    stat.S_ISREG(dst_st.st_mode)
                    and not stat.S_ISLNK(dst_st.st_mode)
                    and dst_st.st_size == src_st.st_size
                    and dst_st.st_mtime_ns == src_st.st_mtime_ns
                ):
                    continue
                remove_path(dst_path)
            shutil.copyfile(src_path, dst_path)
            desired_mode = (stat.S_IMODE(src_mode) & 0o777) | 0o060
            if stat.S_IMODE(src_mode) & 0o100:
                desired_mode |= 0o010
            os.chmod(dst_path, desired_mode)
            os.utime(dst_path, ns=(src_st.st_atime_ns, src_st.st_mtime_ns))

sync_dir("")
"#;

/// Mount point inside `prepare-instance-<id>` where `workspace-stage-<id>` is temporarily mounted
/// while staging the stripped web workspace.
const STAGE_MOUNT: &str = "/mnt/orbit-stage";
/// Temporary Incus disk device name used on `prepare-instance-<id>` during staging.
const STAGE_DEVICE: &str = "workspace-stage";
/// Incus disk device name mounting `workspace-<id>-<sha12>` at `/srv/workspace` on web releases.
pub(super) const WORKSPACE_DEVICE: &str = "workspace";

/// Returns `true` when `split_web_deploy` is a JetStream redelivery of the same operation whose
/// switchover already committed `commit` on this web node.
fn is_web_post_switch_redelivery(
    action: SplitWebAction,
    operation: &str,
    commit: &str,
    expected_live: Option<&str>,
    inventory: &Inventory,
    live_link: Option<&str>,
    candidate_operation: Option<&str>,
) -> bool {
    let switched = inventory.live.as_deref() == Some(commit) || live_link == Some(short(commit));
    if !switched {
        return false;
    }
    match action {
        SplitWebAction::Deploy => {
            let inventory_matches = inventory.live.as_deref() == expected_live
                || (inventory.live.as_deref() == Some(commit)
                    && inventory.old.as_deref() == expected_live);
            inventory_matches && candidate_operation == Some(operation)
        }
        SplitWebAction::Rollback => {
            let post_inventory = inventory.live.as_deref() == Some(commit)
                && inventory.old.as_deref() == expected_live;
            let pre_inventory = live_link == Some(short(commit))
                && inventory.live.as_deref() == expected_live
                && inventory.old.as_deref() == Some(commit);
            post_inventory || pre_inventory
        }
    }
}

/// Resolves `(previous, previous_old)` for `ActivateCandidate` so redelivery after
/// `inventory.json` already names `commit` as live remains idempotent and never discards the
/// retained `old` release.
fn activate_candidate_targets(
    inventory: &Inventory,
    commit: &str,
    requested_previous: Option<&str>,
) -> (Option<String>, Option<String>) {
    if inventory.live.as_deref() == Some(commit) {
        let previous = requested_previous
            .filter(|prev| *prev != commit)
            .map(str::to_owned)
            .or_else(|| inventory.old.clone().filter(|old| old != commit));
        (previous, None)
    } else {
        let previous = requested_previous
            .map(str::to_owned)
            .or_else(|| inventory.live.clone())
            .filter(|prev| prev != commit);
        let previous_old = inventory
            .old
            .clone()
            .filter(|old| old != commit && Some(old) != previous.as_ref());
        (previous, previous_old)
    }
}

/// Persistent staging custom volume holding stripped web workspace snapshots for Instance `id`.
pub(super) fn staging_volume_name(id: u64) -> String {
    format!("workspace-stage-{id}")
}

/// Per-release writable CoW workspace volume on the web node for commit `sha`.
pub(super) fn workspace_volume_name(id: u64, sha: &str) -> String {
    format!("workspace-{id}-{}", short(sha))
}

/// Incus `proxy` device name on a split worker container for `kind`.
pub(super) fn split_proxy_device_name(kind: ExposedServiceKind) -> String {
    format!("orbit-split-{}", kind.as_str())
}

/// What the owners of all grants of split Instance `id` start with.
pub(in crate::executor) fn grant_prefix(id: u64) -> String {
    format!("{}{id}:", grants::SPLIT)
}

/// What the owners of the grants of its release `sha` start with.
pub(in crate::executor) fn release_grants(id: u64, sha: &str) -> String {
    format!("{}{}:", grant_prefix(id), short(sha))
}

/// The Instance whose split worker release `owner` stands for.
pub(in crate::executor) fn grant_instance(owner: &str) -> Option<u64> {
    let rest = owner.strip_prefix(grants::SPLIT)?;
    rest.split(':').next()?.parse().ok()
}

/// The grants that let the web node reach `services` of release `sha`, each with its owner. The owner names the web node's
/// address too: while a rebind is unsettled, the former web node keeps its own.
pub(in crate::executor) fn service_grants(
    id: u64,
    sha: &str,
    services: &[ExposedService],
) -> Result<Vec<(String, Tuple)>, ActionError> {
    services
        .iter()
        .filter_map(|svc| Some((svc, svc.web_peer_ip?)))
        .map(|(svc, source)| {
            let port = NonZeroU16::new(svc.host_port)
                .ok_or("exposed service host_port must be non-zero")?;
            let owner = format!("{}{}:{source}", release_grants(id, sha), svc.kind.as_str());
            let tuple = Tuple {
                source,
                destination: svc.listen_ip,
                port,
            };
            Ok((owner, tuple))
        })
        .collect()
}

/// Where this node keeps what it knows of Instance `id`'s releases.
pub(in crate::executor) fn release_folder(s: &Settings, id: u64) -> PathBuf {
    Paths::new(s, id).private
}

/// The grants of the split services that an agent from before grants had open, as the records of their releases say. That
/// agent kept them by Instance, service and port: `peers` are its entries. `folder` holds an Instance's records
/// ([`release_folder`]).
pub(in crate::executor) fn earlier_grants(
    folder: &dyn Fn(u64) -> PathBuf,
    peers: &BTreeMap<String, (Ipv4Addr, NonZeroU16)>,
) -> Result<Vec<(String, Tuple)>, String> {
    let instances: BTreeSet<u64> = peers.keys().filter_map(|key| grant_instance(key)).collect();
    let mut out = Vec::new();
    for id in instances {
        let folder = folder(id);
        let failed = |error: &dyn std::fmt::Display| format!("read {}: {error}", folder.display());
        let files = match std::fs::read_dir(&folder) {
            Ok(files) => files,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(failed(&error)),
        };
        let releases = format!("instance-{id}-");
        for file in files {
            let file = file.map_err(|error| failed(&error))?;
            let name = file.file_name().to_string_lossy().into_owned();
            let Some(sha) = name
                .strip_prefix(&releases)
                .and_then(|rest| rest.strip_suffix(".json"))
            else {
                continue;
            };
            let bytes = std::fs::read(file.path()).map_err(|error| failed(&error))?;
            let record: Record = serde_json::from_slice(&bytes).map_err(|error| failed(&error))?;
            let open = |svc: &&ExposedService| {
                let key = format!(
                    "{}{}:{}",
                    grant_prefix(id),
                    svc.kind.as_str(),
                    svc.host_port
                );
                peers
                    .get(&key)
                    .is_some_and(|(source, _)| svc.web_peer_ip == Some(*source))
            };
            let services: Vec<_> = record
                .exposed_services
                .iter()
                .filter(open)
                .cloned()
                .collect();
            out.extend(service_grants(id, sha, &services).map_err(|error| error.to_string())?);
        }
    }
    Ok(out)
}

/// Snapshots in `existing` that are not in `keep` and may be pruned from `workspace-stage-<id>`.
pub(super) fn snapshots_to_prune(existing: &[String], keep: &[&str]) -> Vec<String> {
    let mut prune: Vec<String> = existing
        .iter()
        .filter(|snap| !keep.contains(&snap.as_str()))
        .cloned()
        .collect();
    prune.sort();
    prune
}

/// Returns unit names in `units` that are NOT in `exposed` (timers + non-exposed Processes such as
/// Horizon), so quiescing the previous worker leaves its SSR/Nightwatch alive during web switchover.
pub(super) fn non_exposed_units(units: &[UnitState], exposed: &[ExposedService]) -> Vec<String> {
    units
        .iter()
        .filter(|u| !exposed.iter().any(|svc| svc.unit_name == u.name))
        .map(|u| u.name.clone())
        .collect()
}

/// Builds the `--exclude=...` arguments passed to `rsync` when staging `/srv/workspace/` into
/// `workspace-stage-<id>` for the slim web node.
pub(super) fn workspace_rsync_excludes(application: &str, shared_paths: &[String]) -> Vec<String> {
    let mut excludes = vec![
        "--exclude=node_modules".to_owned(),
        "--exclude=.git".to_owned(),
        "--exclude=.env".to_owned(),
        "--exclude=/storage".to_owned(),
        "--exclude=/bootstrap/cache/*".to_owned(),
    ];
    let rel = application
        .strip_prefix(WORKSPACE)
        .map(|r| r.trim_start_matches('/'))
        .unwrap_or_default();
    if !rel.is_empty() {
        excludes.push(format!("--exclude=/{rel}/storage"));
        excludes.push(format!("--exclude=/{rel}/bootstrap/cache/*"));
    }
    for sp in shared_paths {
        let arg = format!("--exclude=/{sp}");
        if !excludes.contains(&arg) {
            excludes.push(arg);
        }
    }
    excludes
}

// ---- Params & validation ----

#[derive(Debug, Deserialize)]
struct WorkerPrepareParams {
    flavor: String,
    instance_id: u64,
    instance_name: String,
    operation: String,
    commit: String,
    #[serde(default)]
    expected_live: Option<String>,
    repository_url: String,
    #[serde(default)]
    source_token: Option<String>,
    branch: String,
    application: String,
    #[serde(default)]
    shared_paths: Vec<String>,
    /// The `.env` the Hub rendered for the worker container. A secret.
    environment: String,
    #[serde(default)]
    steps: Vec<Step>,
    #[serde(default)]
    processes: Vec<Value>,
    #[serde(default)]
    schedules: Vec<orbit_proto::ScheduleDefinition>,
    access: attach::Access,
    #[serde(default)]
    runtime: Option<instances::Selection>,
    push_target: SplitPushTarget,
    #[serde(default)]
    exposed_services: Vec<ExposedService>,
}

#[derive(Debug, Deserialize)]
struct WebDeployParams {
    action: SplitWebAction,
    flavor: String,
    instance_id: u64,
    instance_name: String,
    operation: String,
    commit: String,
    #[serde(default)]
    expected_live: Option<String>,
    #[serde(default)]
    staging_volume: Option<String>,
    #[serde(default)]
    snapshot: Option<String>,
    #[serde(default)]
    artifact: Option<String>,
    #[serde(default)]
    build_bytes: u64,
    routes: Vec<RouteSpec>,
    health_path: String,
    application: String,
    web: Web,
    #[serde(default)]
    shared_paths: Vec<String>,
    /// The `.env` the Hub rendered for the web container (with split SSR/NW overrides). A secret.
    environment: String,
    #[serde(default)]
    after_steps: Vec<Step>,
    access: attach::Access,
    #[serde(default)]
    runtime: Option<instances::Selection>,
}

#[derive(Debug, Deserialize)]
struct WorkerCutoverParams {
    phase: SplitCutoverPhase,
    instance_id: u64,
    commit: String,
    #[serde(default)]
    previous: Option<String>,
    #[serde(default)]
    operation: Option<String>,
    #[serde(default)]
    action: Option<SplitWebAction>,
    #[serde(default)]
    exposed_services: Vec<ExposedService>,
    #[serde(default)]
    previous_work: Vec<UnitState>,
    #[serde(default)]
    units: Vec<Unit>,
    /// The split web transfer a `quiesce_previous` or `restore_quiesced` belongs to: the retained worker records its
    /// work once per transfer.
    #[serde(default)]
    transfer: Option<String>,
}

fn validate_steps(steps: &mut [Step]) -> Result<(), String> {
    use orbit_proto::step_limits::{MAX_SETUP_INPUT_BYTES, MAX_SETUP_INPUTS, normalize_input};
    if steps.len() > 32 {
        return Err("params.steps exceeds maximum step count".into());
    }
    for step in steps {
        if !super::super::machine::valid_step_name(&step.name) {
            return Err(format!("step {}: step name is not valid", step.name));
        }
        if step.inputs.len() > MAX_SETUP_INPUTS {
            return Err(format!(
                "step {}: inputs must be at most {MAX_SETUP_INPUTS} distinct workspace paths",
                step.name
            ));
        }
        for i in 0..step.inputs.len() {
            let path =
                normalize_input(&step.inputs[i], MAX_SETUP_INPUT_BYTES).ok_or_else(|| {
                    format!(
                        "step {}: inputs must be workspace paths without . or ..",
                        step.name
                    )
                })?;
            if step.inputs[..i].iter().any(|prior| prior == path) {
                return Err(format!("step {}: duplicate input {path}", step.name));
            }
            let len = path.len();
            step.inputs[i].truncate(len);
        }
    }
    Ok(())
}

fn validate_operation(operation: &str) -> Result<(), String> {
    if operation.is_empty()
        || !operation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("params.operation is not valid".into());
    }
    Ok(())
}

fn validate_exposed_services(services: &[ExposedService]) -> Result<(), String> {
    for svc in services {
        if svc.host_port == 0 || svc.container_port == 0 {
            return Err(format!(
                "exposed service {} has zero port",
                svc.kind.as_str()
            ));
        }
        if svc.unit_name.is_empty() || svc.unit_name.chars().any(char::is_control) {
            return Err(format!(
                "exposed service {} has invalid unit_name",
                svc.kind.as_str()
            ));
        }
    }
    Ok(())
}

fn check_worker_prepare(p: &mut WorkerPrepareParams) -> Result<(), String> {
    if p.flavor != "production" {
        return Err("params.flavor must be production".into());
    }
    if !is_commit(&p.commit) || p.expected_live.as_deref().is_some_and(|c| !is_commit(c)) {
        return Err("params.commit and params.expected_live must be full commit ids".into());
    }
    if !valid_branch(&p.branch) {
        return Err("params.branch is not a branch name".into());
    }
    if !p.repository_url.starts_with("https://") || p.repository_url.contains(['\n', '\0', ' ']) {
        return Err("params.repository_url must be an https URL".into());
    }
    if !super::super::in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    if p.shared_paths.iter().any(|s| !valid_shared(s)) {
        return Err("params.shared_paths must be workspace paths".into());
    }
    validate_operation(&p.operation)?;
    validate_steps(&mut p.steps)?;
    if !p.push_target.target_base_url.starts_with("https://")
        || p.push_target.target_project.is_empty()
        || p.push_target.target_pool.is_empty()
        || p.push_target.server_cert_pem.is_empty()
        || p.push_target.server_cert_fingerprint.is_empty()
    {
        return Err("params.push_target is incomplete".into());
    }
    validate_exposed_services(&p.exposed_services)?;
    Ok(())
}

fn check_web_deploy(p: &WebDeployParams) -> Result<(), String> {
    if p.flavor != "production" {
        return Err("params.flavor must be production".into());
    }
    if !is_commit(&p.commit) || p.expected_live.as_deref().is_some_and(|c| !is_commit(c)) {
        return Err("params.commit and params.expected_live must be full commit ids".into());
    }
    if !super::super::in_workspace(&p.application)
        || !p
            .web
            .root
            .as_deref()
            .is_some_and(super::super::in_workspace)
        || !super::super::in_workspace(&p.web.application)
    {
        return Err("params.application and params.web must be inside the workspace".into());
    }
    if p.health_path != orbit_proto::production::HEALTH_PATH {
        return Err("params.health_path must be /up".into());
    }
    if p.routes.is_empty()
        || p.routes.iter().any(|r| {
            !orbit_caddy::site::valid_domain(&r.domain)
                || !matches!(r.publication.as_str(), "private" | "public")
        })
    {
        return Err("params.routes must name at least one domain, private or public".into());
    }
    if p.shared_paths.iter().any(|s| !valid_shared(s)) {
        return Err("params.shared_paths must be workspace paths".into());
    }
    validate_operation(&p.operation)?;
    if p.after_steps.len() > 32 {
        return Err("params.after_steps exceeds maximum step count".into());
    }
    for step in &p.after_steps {
        if !super::super::machine::valid_step_name(&step.name) {
            return Err(format!("step {}: step name is not valid", step.name));
        }
        if !step.inputs.is_empty() {
            return Err("params.after_steps cannot declare inputs".into());
        }
    }
    if p.action == SplitWebAction::Deploy {
        if p.staging_volume
            .as_deref()
            .is_none_or(|v| v.is_empty() || v.contains('/'))
        {
            return Err("params.staging_volume is required for split web deploy".into());
        }
        if p.snapshot
            .as_deref()
            .is_none_or(|s| s.is_empty() || s.contains('/'))
        {
            return Err("params.snapshot is required for split web deploy".into());
        }
    }
    Ok(())
}

fn check_worker_cutover(p: &WorkerCutoverParams) -> Result<(), String> {
    if !is_commit(&p.commit) || p.previous.as_deref().is_some_and(|c| !is_commit(c)) {
        return Err("params.commit and params.previous must be full commit ids".into());
    }
    if let Some(op) = p.operation.as_deref() {
        validate_operation(op)?;
    }
    validate_exposed_services(&p.exposed_services)?;
    if let Some(transfer) = p.transfer.as_deref() {
        let valid = (8..=64).contains(&transfer.len())
            && transfer
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !valid {
            return Err("params.transfer is 8 to 64 letters, digits, - or _".into());
        }
    }
    match p.phase {
        SplitCutoverPhase::RestoreQuiesced if p.transfer.is_none() => {
            Err("params.transfer is required to restore quiesced work".into())
        }
        SplitCutoverPhase::QuiescePrevious | SplitCutoverPhase::RestoreQuiesced => Ok(()),
        // It has params of its own.
        SplitCutoverPhase::SettleGrants => Err("params.phase does not fit the others".into()),
        _ if p.transfer.is_some() => {
            Err("params.transfer belongs only to quiesce_previous and restore_quiesced".into())
        }
        _ => Ok(()),
    }
}

// ---- Low-level device / firewall / volume helpers ----

pub(super) fn ensure_disk_device(
    project: &str,
    container: &str,
    device: &str,
    pool: &str,
    volume: &str,
    mount_path: &str,
) -> Result<(), ActionError> {
    orbit_incus::device_ensure(&DeviceRequest {
        project: project.into(),
        instance: container.into(),
        device: device.into(),
        timeout_ms: 60_000,
        config: Some(
            [
                ("type", "disk"),
                ("pool", pool),
                ("source", volume),
                ("path", mount_path),
            ]
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        ),
        ..DeviceRequest::default()
    })
    .map(drop)
    .map_err(|f| ActionError::from(incus::incus_error(f)))
}

fn remove_device(project: &str, container: &str, device: &str) -> Result<(), ActionError> {
    orbit_incus::device_ensure(&DeviceRequest {
        project: project.into(),
        instance: container.into(),
        device: device.into(),
        state: State::Absent,
        timeout_ms: 60_000,
        ..DeviceRequest::default()
    })
    .map(drop)
    .map_err(|f| ActionError::from(incus::incus_error(f)))
}

/// Lets the web node reach the `services` of release `sha` of Instance `id`. From here on another release may come to serve,
/// also one without any service. So all grants of the Instance are unsettled, and stay open, until the Hub knows which
/// release the web node serves ([`settle_grants`]).
fn open_services(
    s: &Settings,
    id: u64,
    sha: &str,
    services: &[ExposedService],
) -> Result<(), ActionError> {
    grants::unsettle(s, &grant_prefix(id))?;
    for (owner, tuple) in service_grants(id, sha, services)? {
        grants::grant(s, &owner, &[tuple], End::Unsettled)?;
    }
    Ok(())
}

/// Attaches the proxy devices of release `sha`'s services and lets the web node reach them ([`open_services`]).
fn install_exposed_services(
    node: &Node<'_>,
    sha: &str,
    services: &[ExposedService],
) -> Result<(), ActionError> {
    let container = node.name(sha);
    for svc in services {
        let dev_name = split_proxy_device_name(svc.kind);
        let listen = format!("tcp:{}:{}", svc.listen_ip, svc.host_port);
        let connect = format!("tcp:127.0.0.1:{}", svc.container_port);
        orbit_incus::device_ensure(&DeviceRequest {
            project: node.project_name().into(),
            instance: container.clone(),
            device: dev_name,
            timeout_ms: 60_000,
            config: Some(
                [
                    ("type", "proxy"),
                    ("listen", listen.as_str()),
                    ("connect", connect.as_str()),
                ]
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            ),
            ..DeviceRequest::default()
        })
        .map_err(incus::incus_error)?;
    }
    open_services(node.s(), node.id(), sha, services)
}

/// Settles the grants of the Instance's worker releases by `live`, the release its web node at `web` really serves. A release that
/// has a record here gets what the record says, so the grants of the one that serves come back if they were lost.
fn settle_grants(
    node: &mut Node<'_>,
    live: Option<&str>,
    web: Option<Ipv4Addr>,
) -> Result<(), ActionError> {
    let id = node.id();
    let record = match live {
        Some(live) => node.record(live)?,
        None => None,
    };
    let services = match (live, &record) {
        (Some(live), Some(record)) => Some(service_grants(id, live, &record.exposed_services)?),
        _ => None,
    };
    let live = live.map(|live| release_grants(id, live));
    grants::settle(
        node.s(),
        &grant_prefix(id),
        live.as_deref(),
        web,
        services.as_deref(),
    )?;
    Ok(())
}

/// Whether `next` is `current` with only its peer addresses changed: the same services, units and ports, in order.
fn same_service_ports(current: &[ExposedService], next: &[ExposedService]) -> bool {
    current.len() == next.len()
        && current.iter().zip(next).all(|(a, b)| {
            a.kind == b.kind
                && a.unit_name == b.unit_name
                && a.host_port == b.host_port
                && a.container_port == b.container_port
        })
}

/// Rebinds the exposed services of the retained live worker release `sha` to the node its web release serves from: a
/// split web transfer sends the release's own services with the listen and web peer addresses of the new web node.
/// Ports never change. The proxy devices, the grants and the release record follow, so a later rollback of this release
/// reinstalls the moved peer. The former web node keeps its grant until the Hub settles the move.
fn rebind_exposed_services(
    node: &mut Node<'_>,
    sha: &str,
    services: &[ExposedService],
) -> Result<(), ActionError> {
    let mut record = node.record(sha)?.ok_or_else(|| {
        ActionError::coded(
            "deployment.selection_invalid",
            "the worker's live release has no record",
        )
    })?;
    if !same_service_ports(&record.exposed_services, services) {
        return Err(ActionError::coded(
            "deployment.selection_invalid",
            "the exposed services differ from the worker's live release beyond their peer addresses",
        ));
    }
    install_exposed_services(node, sha, services)?;
    if record.exposed_services != services {
        record.exposed_services = services.to_vec();
        node.save_record(sha, &record)?;
    }
    Ok(())
}

fn prewarm_exposed_services(
    project: &str,
    container: &str,
    services: &[ExposedService],
) -> Result<(), ActionError> {
    let units: Vec<String> = services.iter().map(|s| s.unit_name.clone()).collect();
    if units.is_empty() {
        return Ok(());
    }
    let mut argv = vec!["systemctl", "start", "--"];
    argv.extend(units.iter().map(String::as_str));
    exec(project, container, 120, &argv)?;
    wait_active(project, container, &units)
        .map_err(|e| ActionError::coded("deployment.not_ready", format_args!("{e}")))
}

fn remove_exposed_proxy_devices(project: &str, container: &str) -> Result<(), ActionError> {
    if incus::instance(project, container)?.is_none() {
        return Ok(());
    }
    for kind in [ExposedServiceKind::Ssr, ExposedServiceKind::Nightwatch] {
        remove_device(project, container, &split_proxy_device_name(kind))?;
    }
    Ok(())
}

fn delete_workspace_volume(project: &str, pool: &str, volume: &str) -> Result<(), ActionError> {
    orbit_incus::volume_ensure(&VolumeRequest {
        project: project.into(),
        pool: pool.into(),
        name: volume.into(),
        state: State::Absent,
        with_snapshots: true,
        timeout_ms: 300_000,
        ..VolumeRequest::default()
    })
    .map(drop)
    .map_err(|f| ActionError::from(incus::incus_error(f)))
}

// ---- Action 1: instance.split_worker_prepare ----

/// `instance.split_worker_prepare` (runs on `worker_node`).
pub fn split_worker_prepare(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let mut p: WorkerPrepareParams = parse(params)?;
    check_worker_prepare(&mut p)?;

    let mut phases = Phases::default();
    let mut node = Node::new(ctx, p.instance_id, None)?;
    let _lock = node.lock()?;
    let inventory = node.inventory()?;
    if node.live_link()?.as_deref() != p.expected_live.as_deref().map(short)
        || inventory.live != p.expected_live
    {
        return Err(ActionError::coded(
            "deployment.selection_invalid",
            "admitted live differs from the worker release inventory",
        ));
    }
    if [&inventory.live, &inventory.old].contains(&&Some(p.commit.clone())) {
        return Err(ActionError::coded(
            "deployment.selection_invalid",
            "the commit is already retained as live or old: deploy another commit, or roll back to old",
        ));
    }

    let mut failed_steps: Vec<String> = Vec::new();
    let (units, artifact, build_bytes) = phases.run("build", || {
        node.wake_preparation_for(
            &p.operation,
            &p.repository_url,
            &p.branch,
            p.source_token.as_deref(),
            p.runtime.as_ref(),
        )?;
        node.checkout_for(
            &p.commit,
            &p.repository_url,
            &p.branch,
            p.source_token.as_deref(),
            &p.application,
        )?;
        let prep = node.prep();
        node.shared_links_in(&prep, &p.application, &p.shared_paths)?;
        let units = node.install_worker_in(
            &prep,
            &p.access,
            &p.application,
            &p.environment,
            &p.processes,
            &p.schedules,
        )?;

        let step_names: Vec<String> = p.steps.iter().map(|s| s.name.clone()).collect();
        let mut all_inputs: Vec<String> = Vec::new();
        for step in &p.steps {
            for path in &step.inputs {
                if !all_inputs.contains(path) {
                    all_inputs.push(path.clone());
                }
            }
        }
        let input_map: HashMap<String, Option<String>> = if all_inputs.is_empty() {
            HashMap::new()
        } else {
            let ids = node.input_ids(&all_inputs)?;
            all_inputs.into_iter().zip(ids).collect()
        };

        for (index, step) in p.steps.iter().enumerate() {
            crate::executor::cancellation::checkpoint()?;
            let step_digest = if step.inputs.is_empty() {
                None
            } else {
                let ids: Vec<Option<String>> = step
                    .inputs
                    .iter()
                    .map(|path| input_map.get(path).cloned().flatten())
                    .collect();
                production_step_digest(step, &ids)
            };
            if step_digest.is_some() && node.step_record(&step.name)? == step_digest {
                crate::executor::progress::report(
                    &format!("step:{}", step.name),
                    "skipped",
                    None,
                    None,
                );
                continue;
            }
            if !step.inputs.is_empty() {
                node.set_step_record(&step.name, None, &step_names)?;
            }
            if let Err(e) = node.run_step_for(
                &prep,
                &p.instance_name,
                &p.application,
                StepMount::WithPkgCache,
                step,
            ) {
                if step.required {
                    return Err(ActionError::coded(
                        "deployment.step_failed",
                        format_args!("build step {} ({}) failed: {e}", index + 1, step.name),
                    ));
                }
                failed_steps.push(step.name.clone());
            } else if let Some(d) = step_digest.as_deref() {
                node.set_step_record(&step.name, Some(d), &step_names)?;
            }
        }

        let artifact = node.digest_for(&p.application)?;
        if !artifact
            .strip_prefix("sha256:")
            .is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(ActionError::coded(
                "deployment.step_failed",
                "invalid build digest",
            ));
        }
        let build_bytes = node.build_bytes()?;
        Ok(Outcome::Done((units, artifact, build_bytes)))
    })?;

    let candidate_name = node.name(&p.commit);

    // Clone candidate worker container, attach proxy devices + grants, and pre-warm exposed services.
    let prepare_candidate: Result<(String, String), ActionError> = (|| {
        phases.run("clone", || {
            // Clear any stale candidate left by an earlier failed attempt of this commit.
            if incus::instance(node.project_name(), &candidate_name)?.is_some() {
                delete_container(None, node.project_name(), &candidate_name)?;
            }
            node.clone_candidate_for(&p.commit, &p.operation, &artifact)?;
            attach::converge(
                node.s(),
                p.instance_id,
                node.project_name(),
                &candidate_name,
                &p.access,
            )?;
            Ok(Outcome::Done(()))
        })?;

        phases.run("expose", || {
            install_exposed_services(&node, &p.commit, &p.exposed_services)?;
            prewarm_exposed_services(node.project_name(), &candidate_name, &p.exposed_services)?;
            Ok(Outcome::Done(()))
        })?;

        let (staging_vol, snap) = phases.run("stage_and_push", || {
            let pool = instances::pool(node.s(), FLAVOR);
            let staging_vol = staging_volume_name(p.instance_id);
            let snap = short(&p.commit).to_owned();
            let prep = node.prep();

            orbit_incus::volume_ensure(&VolumeRequest {
                project: node.project_name().into(),
                pool: pool.clone(),
                name: staging_vol.clone(),
                timeout_ms: 120_000,
                ..VolumeRequest::default()
            })
            .map_err(incus::incus_error)?;

            ensure_disk_device(
                node.project_name(),
                &prep,
                STAGE_DEVICE,
                &pool,
                &staging_vol,
                STAGE_MOUNT,
            )?;
            let stage_result: Result<(), ActionError> = (|| {
                let excludes = workspace_rsync_excludes(&p.application, &p.shared_paths);
                let stage_script = r#"py=$1; shift
install -d -o agent -g www-data -m 2770 /mnt/orbit-stage
setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX /mnt/orbit-stage
if command -v rsync >/dev/null 2>&1; then
  runuser -u agent -- rsync -a -A -X --delete "$@" /srv/workspace/ /mnt/orbit-stage/
else
  runuser -u agent -- python3 -c "$py" /srv/workspace /mnt/orbit-stage "$@"
fi"#;
                let mut args: Vec<&str> = Vec::with_capacity(excludes.len() + 1);
                args.push(STAGE_SYNC_PYTHON);
                args.extend(excludes.iter().map(String::as_str));
                node.sh(&prep, 600, stage_script, &args)?;
                let stamp = format_release_stamp(&p.commit, p.instance_id);
                push_file(
                    node.project_name(),
                    &prep,
                    &format!("{STAGE_MOUNT}/{ORBIT_RELEASE_STAMP_FILE}"),
                    AGENT_UID,
                    APP_GID,
                    "0644",
                    stamp.as_bytes(),
                )?;
                Ok(())
            })();
            let detach_result = remove_device(node.project_name(), &prep, STAGE_DEVICE);
            stage_result?;
            detach_result?;

            let local = Local::default();
            let snap_deadline = Instant::now() + Duration::from_secs(120);
            let existing = local
                .volume_snapshot_list(node.project_name(), &pool, &staging_vol, snap_deadline)
                .map_err(incus::incus_error)?;
            if existing.iter().any(|s| s == &snap) {
                local
                    .volume_snapshot_delete(
                        node.project_name(),
                        &pool,
                        &staging_vol,
                        &snap,
                        snap_deadline,
                    )
                    .map_err(incus::incus_error)?;
            }
            local
                .volume_snapshot_create(
                    node.project_name(),
                    &pool,
                    &staging_vol,
                    &snap,
                    snap_deadline,
                )
                .map_err(incus::incus_error)?;

            let mut keep: Vec<&str> = vec![snap.as_str()];
            if let Some(live) = inventory.live.as_deref() {
                keep.push(short(live));
            }
            if let Some(old) = inventory.old.as_deref() {
                keep.push(short(old));
            }
            for stale in snapshots_to_prune(&existing, &keep) {
                local
                    .volume_snapshot_delete(
                        node.project_name(),
                        &pool,
                        &staging_vol,
                        &stale,
                        snap_deadline,
                    )
                    .map_err(incus::incus_error)?;
            }

            let (client_cert_pem, client_key_raw) = peer::load_client_identity(node.s())?;
            let client_key_pem = Zeroizing::new(client_key_raw);
            local
                .volume_push_refresh(
                    &VolumePushRefresh {
                        source_project: node.project_name(),
                        source_pool: &pool,
                        source_volume: &staging_vol,
                        target_project: &p.push_target.target_project,
                        target_pool: &p.push_target.target_pool,
                        target_volume: &staging_vol,
                        target: &PeerTls {
                            base_url: &p.push_target.target_base_url,
                            client_cert_pem: &client_cert_pem,
                            client_key_pem: &client_key_pem,
                            server_cert_pem: &p.push_target.server_cert_pem,
                            server_cert_sha256: Some(&p.push_target.server_cert_fingerprint),
                        },
                    },
                    Instant::now() + Duration::from_secs(600),
                )
                .map_err(incus::incus_error)?;

            Ok(Outcome::Done((staging_vol, snap)))
        })?;

        Ok((staging_vol, snap))
    })();

    let (staging_vol, snap) = match prepare_candidate {
        Ok(res) => res,
        Err(err) => {
            // Best-effort cleanup of the failed candidate worker. Its grants end when the Hub settles this deploy.
            let _ = delete_container(None, node.project_name(), &candidate_name);
            let _ = node.discard_seal(&p.operation);
            let _ = node.park_preparation();
            return Err(err);
        }
    };

    // Best-effort park preparation container now that staging & clone finished.
    let _ = phases.run("park_preparation", || match node.park_preparation() {
        Ok(()) => Ok(Outcome::Done(())),
        Err(error) => {
            tracing::warn!(%error, "parking split preparation container failed; continuing");
            Ok(Outcome::Skipped(()))
        }
    });

    node.save_record(
        &p.commit,
        &Record {
            artifact: artifact.clone(),
            units: units.clone(),
            build_bytes,
            exposed_services: p.exposed_services.clone(),
        },
    )?;

    Ok(json!({
        "container": candidate_name,
        "artifact": artifact,
        "build_bytes": build_bytes,
        "staging_volume": staging_vol,
        "snapshot": snap,
        "exposed_services": p.exposed_services,
        "units": units,
        "best_effort_failed": failed_steps,
        "phases": phases.to_value(),
    }))
}

// ---- Action 2: instance.split_web_deploy ----

/// `instance.split_web_deploy` (runs on web `instance.node` for both `deploy` and `rollback`).
pub fn split_web_deploy(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let p: WebDeployParams = parse(params)?;
    check_web_deploy(&p)?;

    let mut phases = Phases::default();
    let mut node = Node::new(ctx, p.instance_id, None)?;
    let _lock = node.lock()?;
    let inventory = node.inventory()?;
    let live_link = node.live_link()?;
    let pool = instances::pool(node.s(), FLAVOR);
    let candidate_name = node.name(&p.commit);
    let workspace_vol = workspace_volume_name(p.instance_id, &p.commit);

    let candidate_operation = if inventory.live.as_deref() == Some(p.commit.as_str())
        || live_link.as_deref() == Some(short(&p.commit))
    {
        incus::instance(node.project_name(), &candidate_name)?
            .and_then(|c| c.config.get(&format!("{KEY}operation")).cloned())
    } else {
        None
    };
    let already_switched = is_web_post_switch_redelivery(
        p.action,
        &p.operation,
        &p.commit,
        p.expected_live.as_deref(),
        &inventory,
        live_link.as_deref(),
        candidate_operation.as_deref(),
    );

    if !already_switched {
        if live_link.as_deref() != p.expected_live.as_deref().map(short)
            || inventory.live != p.expected_live
        {
            return Err(ActionError::coded(
                "deployment.selection_invalid",
                "admitted live differs from the web release inventory",
            ));
        }
        match p.action {
            SplitWebAction::Deploy
                if [&inventory.live, &inventory.old].contains(&&Some(p.commit.clone())) =>
            {
                return Err(ActionError::coded(
                    "deployment.selection_invalid",
                    "the commit is already retained as live or old: deploy another commit, or roll back to old",
                ));
            }
            SplitWebAction::Rollback if inventory.old.as_deref() != Some(p.commit.as_str()) => {
                return Err(ActionError::coded(
                    "rollback.release_not_retained",
                    "the selected release is not old",
                ));
            }
            _ => {}
        }
    }

    let artifact = match p.action {
        SplitWebAction::Deploy => p
            .artifact
            .clone()
            .unwrap_or_else(|| format!("sha256:{}", p.commit)),
        SplitWebAction::Rollback => node
            .record(&p.commit)?
            .map(|r| r.artifact)
            .or_else(|| node.artifact(&p.commit).ok())
            .unwrap_or_else(|| format!("sha256:{}", p.commit)),
    };

    let previous = p.expected_live.clone();
    let previous_old = if already_switched && inventory.live.as_deref() == Some(p.commit.as_str()) {
        None
    } else {
        inventory.old.clone()
    };

    let ip = if already_switched {
        // JetStream redelivery after switchover: ensure the switched web release is awake and
        // enabled, skip materialize/switch, and finish post-switch steps idempotently.
        node.resume(&p.commit)?;
        node.enable(&p.commit, &[])?;
        node.address(&p.commit)?
    } else {
        // Materialize or wake candidate web container and verify local readiness.
        let prepare_res: Result<String, ActionError> = (|| match p.action {
            SplitWebAction::Deploy => {
                let staging_volume = p
                    .staging_volume
                    .as_deref()
                    .ok_or("params.staging_volume is required")?;
                let snapshot = p.snapshot.as_deref().ok_or("params.snapshot is required")?;

                phases.run("materialize_web", || {
                    let shared_vol = ensure_volume(node.s(), p.instance_id)?;
                    // Clear any leftover failed attempt for this commit.
                    delete_container(None, node.project_name(), &candidate_name)?;
                    delete_workspace_volume(node.project_name(), &pool, &workspace_vol)?;

                    Local::default()
                        .volume_copy_local(
                            node.project_name(),
                            &pool,
                            &format!("{staging_volume}/{snapshot}"),
                            &workspace_vol,
                            VolumeCopyScope::VolumeOnly,
                            Instant::now() + Duration::from_secs(300),
                        )
                        .map_err(incus::incus_error)?;

                    create_from_image(
                        node.s(),
                        FLAVOR,
                        &candidate_name,
                        Some(vec!["default".into()]),
                    )?;

                    let target = format!("instance-{}", p.instance_id);
                    node.config_set(
                        &candidate_name,
                        &[
                            ("boot.autostart", "false"),
                            (&format!("{KEY}target"), &target),
                            (&format!("{KEY}operation"), &p.operation),
                            (&format!("{KEY}commit"), &p.commit),
                            (&format!("{KEY}artifact"), &artifact),
                            (&format!("{KEY}role"), "candidate"),
                        ],
                    )?;
                    attach_shared(
                        None,
                        node.project_name(),
                        &candidate_name,
                        &pool,
                        &shared_vol,
                    )?;
                    ensure_disk_device(
                        node.project_name(),
                        &candidate_name,
                        WORKSPACE_DEVICE,
                        &pool,
                        &workspace_vol,
                        WORKSPACE,
                    )?;
                    let selection = p
                        .runtime
                        .clone()
                        .unwrap_or_else(instances::default_selection);
                    super::super::record_selection(
                        node.s(),
                        FLAVOR,
                        node.project_name(),
                        &candidate_name,
                        &selection,
                    )?;
                    own_machine_id(node.project_name(), &candidate_name)?;
                    start_container(node.project_name(), &candidate_name, None)?;
                    node.install_web_in(
                        &candidate_name,
                        &p.access,
                        &p.application,
                        &p.environment,
                        &p.web,
                    )?;
                    node.shared_links_in(&candidate_name, &p.application, &p.shared_paths)?;
                    let artisan = format!("{}/artisan", p.application);
                    if pull_file(node.project_name(), &candidate_name, &artisan)?.is_some() {
                        for cmd in ["config:cache", "route:cache", "view:cache"] {
                            let _ = as_agent(
                                node.project_name(),
                                &candidate_name,
                                &p.application,
                                120,
                                &[],
                                &["php", "artisan", cmd, "--no-interaction"],
                            );
                        }
                    }
                    Ok(Outcome::Done(()))
                })?;

                phases.run("ready", || {
                    let ip = node.ready_check_in(
                        &p.commit,
                        &p.application,
                        LinkCheck::Verify,
                        &p.health_path,
                        &p.routes,
                    )?;
                    Ok(Outcome::Done(ip))
                })
            }
            SplitWebAction::Rollback => {
                phases.run("reawaken_web", || {
                    node.resume(&p.commit)?;
                    node.install_web_in(
                        &candidate_name,
                        &p.access,
                        &p.application,
                        &p.environment,
                        &p.web,
                    )?;
                    let cached = format!("{}/bootstrap/cache/config.php", p.application);
                    if pull_file(node.project_name(), &candidate_name, &cached)?.is_some() {
                        as_agent(
                            node.project_name(),
                            &candidate_name,
                            &p.application,
                            120,
                            &[],
                            &["php", "artisan", "config:cache", "--no-interaction"],
                        )
                        .map_err(|e| {
                            ActionError::coded(
                                "deployment.step_failed",
                                format_args!("config:cache: {e}"),
                            )
                        })?;
                    }
                    Ok(Outcome::Done(()))
                })?;

                phases.run("ready", || {
                    let ip = node.ready_check_in(
                        &p.commit,
                        &p.application,
                        LinkCheck::Skip,
                        &p.health_path,
                        &p.routes,
                    )?;
                    Ok(Outcome::Done(ip))
                })
            }
        })();

        let ip = match prepare_res {
            Ok(ip) => ip,
            Err(err) => {
                match p.action {
                    SplitWebAction::Deploy => {
                        let _ = delete_container(None, node.project_name(), &candidate_name);
                        let _ = delete_workspace_volume(node.project_name(), &pool, &workspace_vol);
                    }
                    SplitWebAction::Rollback => {
                        let _ = node.stop_web(&p.commit);
                        let _ = node.retire(&p.commit);
                    }
                }
                return Err(err);
            }
        };

        // Switchover: Caddy upstream + live symlink + enable FrankenPHP + public HTTPS /up x3.
        let saved_upstream = node.upstream()?;
        let upstream = node.dial_to(&ip);

        let switch_res: Result<(), ActionError> = (|| {
            phases.run("switch", || {
                node.route_switch(Some(&upstream), Some(&p.commit))?;
                node.enable(&p.commit, &[])?;
                Ok(Outcome::Done(()))
            })?;
            phases.run("public_ready", || {
                let port = node.s().effective().https_port;
                let ca = node.fleet_root(&p.routes);
                probe_public_rounds(
                    &orbit_host::NodeSystem::new(),
                    &p.routes,
                    port,
                    &p.health_path,
                    ca.as_deref(),
                    3,
                    Duration::from_secs(60),
                )?;
                Ok(Outcome::Done(()))
            })
        })();

        if let Err(err) = switch_res {
            // Reverse Caddy + live symlink back to previous live and clean up failed candidate.
            if let Some(prev) = &previous {
                let _ = node.thaw_if_frozen(prev);
            }
            let restore_err = node
                .route_switch(saved_upstream.as_deref(), previous.as_deref())
                .err();
            let _ = node.disable_web(&p.commit);
            let _ = node.set_autostart(&p.commit, false);
            let _ = node.stop_web(&p.commit);
            match p.action {
                SplitWebAction::Deploy => {
                    let _ = delete_container(None, node.project_name(), &candidate_name);
                    let _ = delete_workspace_volume(node.project_name(), &pool, &workspace_vol);
                }
                SplitWebAction::Rollback => {
                    let _ = node.retire(&p.commit);
                }
            }
            return Err(match restore_err {
                Some(r) => {
                    err.map_message(|text| format!("{text}; restoring previous failed: {r}"))
                }
                None => err,
            });
        }

        ip
    };

    // Verified: record inventory & release metadata, drain/retire previous web, run after_steps, discard old-before.
    let build_bytes = match p.action {
        SplitWebAction::Deploy => p.build_bytes,
        SplitWebAction::Rollback => node
            .record(&p.commit)?
            .map_or(p.build_bytes, |r| r.build_bytes),
    };
    node.save_record(
        &p.commit,
        &Record {
            artifact: artifact.clone(),
            units: Vec::new(),
            build_bytes,
            exposed_services: Vec::new(),
        },
    )?;
    let target_inventory = Inventory {
        live: Some(p.commit.clone()),
        old: previous.clone(),
    };
    if inventory != target_inventory {
        node.save_inventory(&target_inventory)?;
    }

    if let Some(prev) = &previous
        && prev != &p.commit
    {
        phases.run("retire_previous", || {
            if !node.parked(prev)? {
                node.thaw_if_frozen(prev)?;
                node.stop_web(prev)?;
                node.retire(prev)?;
            }
            Ok(Outcome::Done(()))
        })?;
    }

    let mut failed_steps: Vec<String> = Vec::new();
    if p.action == SplitWebAction::Deploy && !p.after_steps.is_empty() {
        phases.run("after_activation", || {
            for (index, step) in p.after_steps.iter().enumerate() {
                if let Err(e) = node.run_step_for(
                    &candidate_name,
                    &p.instance_name,
                    &p.application,
                    StepMount::ReleaseOnly,
                    step,
                ) {
                    if step.required {
                        return Err(ActionError::coded(
                            "deployment.step_failed",
                            format_args!(
                                "after_activation step {} ({}) failed: {e}",
                                index + 1,
                                step.name
                            ),
                        ));
                    }
                    failed_steps.push(step.name.clone());
                }
            }
            Ok(Outcome::Done(()))
        })?;
    }

    if let Some(discard_sha) = &previous_old
        && discard_sha != &p.commit
        && Some(discard_sha) != previous.as_ref()
    {
        phases.run("discard_old", || {
            node.discard(discard_sha)?;
            let old_vol = workspace_volume_name(p.instance_id, discard_sha);
            delete_workspace_volume(node.project_name(), &pool, &old_vol)?;
            Ok(Outcome::Done(()))
        })?;
    }

    Ok(json!({
        "action": p.action,
        "container": candidate_name,
        "address": ip,
        "artifact": artifact,
        "build_bytes": build_bytes,
        "live": p.commit,
        "old": previous,
        "best_effort_failed": failed_steps,
        "phases": phases.to_value(),
    }))
}

// ---- Action 3: instance.split_worker_cutover ----

/// `instance.split_worker_cutover` (runs on `worker_node`).
pub fn split_worker_cutover(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if params["phase"] == json!(SplitCutoverPhase::SettleGrants) {
        let p: SettleGrants = parse(params)?;
        if p.live.as_deref().is_some_and(|live| !is_commit(live)) {
            return Err("params.live must be a full commit id".into());
        }
        let mut node = Node::new(ctx, p.instance_id, None)?;
        let _lock = node.lock()?;
        settle_grants(&mut node, p.live.as_deref(), p.web_peer)?;
        return Ok(json!({"settled": p.live}));
    }
    let p: WorkerCutoverParams = parse(params)?;
    check_worker_cutover(&p)?;

    let mut node = Node::new(ctx, p.instance_id, None)?;
    let _lock = node.lock()?;
    let inventory = node.inventory()?;

    match p.phase {
        SplitCutoverPhase::QuiescePrevious => {
            let Some(prev) = p.previous.clone().or(inventory.live.clone()) else {
                return Ok(json!({"previous_work": []}));
            };
            let prev_exposed = node
                .record(&prev)?
                .map(|r| r.exposed_services)
                .unwrap_or_default();
            if let Some(transfer) = p.transfer.as_deref() {
                // A split web transfer: the work is recorded once, so a repeated drain keeps what ran before it.
                let previous_work = super::transfer::quiesce_retained_worker(
                    &mut node,
                    transfer,
                    &prev,
                    &prev_exposed,
                )?;
                if !p.exposed_services.is_empty() {
                    rebind_exposed_services(&mut node, &prev, &p.exposed_services)?;
                }
                return Ok(json!({"previous_work": previous_work}));
            }
            node.thaw_if_frozen(&prev)?;
            let previous_work = if node.running(&prev)? {
                let work = node.capture_work(&prev)?;
                let to_stop = non_exposed_units(&work, &prev_exposed);
                if !to_stop.is_empty() {
                    node.stop_work(&prev, &to_stop)?;
                }
                work
            } else {
                Vec::new()
            };
            Ok(json!({"previous_work": previous_work}))
        }
        SplitCutoverPhase::RestoreQuiesced => {
            let transfer = p.transfer.as_deref().unwrap_or_default();
            if inventory.live.as_deref() != Some(p.commit.as_str()) {
                return Err(ActionError::coded(
                    "deployment.selection_invalid",
                    "the worker's live release is not the commit",
                ));
            }
            node.thaw_if_frozen(&p.commit)?;
            if !p.exposed_services.is_empty() {
                rebind_exposed_services(&mut node, &p.commit, &p.exposed_services)?;
            }
            let restored =
                super::transfer::restore_retained_worker(&mut node, transfer, &p.commit)?;
            Ok(json!({"restored_work": restored}))
        }
        SplitCutoverPhase::RollbackPrepare => {
            if inventory.old.as_deref() != Some(p.commit.as_str()) {
                return Err(ActionError::coded(
                    "rollback.release_not_retained",
                    "the selected worker release is not old",
                ));
            }
            let old_record = node.record(&p.commit)?.ok_or_else(|| {
                ActionError::coded(
                    "rollback.release_not_retained",
                    "the retained worker release has no record",
                )
            })?;
            let old_container = node.name(&p.commit);
            node.resume(&p.commit)?;
            install_exposed_services(&node, &p.commit, &old_record.exposed_services)?;
            prewarm_exposed_services(
                node.project_name(),
                &old_container,
                &old_record.exposed_services,
            )?;

            let previous_work = if let Some(current_live) = inventory.live.clone() {
                let live_exposed = node
                    .record(&current_live)?
                    .map(|r| r.exposed_services)
                    .unwrap_or_default();
                node.thaw_if_frozen(&current_live)?;
                if node.running(&current_live)? {
                    let work = node.capture_work(&current_live)?;
                    let to_stop = non_exposed_units(&work, &live_exposed);
                    if !to_stop.is_empty() {
                        node.stop_work(&current_live, &to_stop)?;
                    }
                    work
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };

            Ok(json!({
                "exposed_services": old_record.exposed_services,
                "previous_work": previous_work,
                "units": old_record.units,
            }))
        }
        SplitCutoverPhase::SettleGrants => unreachable!("answered before"),
        SplitCutoverPhase::ActivateCandidate => {
            let candidate_name = node.name(&p.commit);
            let record = node.record(&p.commit)?;
            let units = if p.units.is_empty() {
                record.as_ref().map(|r| r.units.clone()).unwrap_or_default()
            } else {
                p.units.clone()
            };
            node.resume(&p.commit)?;
            let active_units: Vec<String> = units
                .iter()
                .filter(|u| u.running)
                .map(|u| u.name.clone())
                .collect();
            if !active_units.is_empty() {
                let mut argv = vec!["systemctl", "enable", "--no-reload", "--now", "--"];
                argv.extend(active_units.iter().map(String::as_str));
                exec(node.project_name(), &candidate_name, 120, &argv)?;
                wait_active(node.project_name(), &candidate_name, &active_units)
                    .map_err(|e| ActionError::coded("deployment.not_ready", format_args!("{e}")))?;
            }
            node.set_autostart(&p.commit, true)?;

            let (previous, previous_old) =
                activate_candidate_targets(&inventory, &p.commit, p.previous.as_deref());

            // Discard any superseded `previous_old` before updating `inventory.json` so a
            // redelivery after a `retire(prev)` failure cannot lose track of it.
            if let Some(discard_sha) = &previous_old
                && discard_sha != &p.commit
                && Some(discard_sha) != previous.as_ref()
            {
                node.discard(discard_sha)?;
            }

            let target_inventory = Inventory {
                live: Some(p.commit.clone()),
                old: previous.clone(),
            };
            if inventory != target_inventory {
                node.save_inventory(&target_inventory)?;
            }
            node.set_live_link(Some(&p.commit))?;

            if let Some(prev) = &previous
                && prev != &p.commit
            {
                if !node.parked(prev)? {
                    node.thaw_if_frozen(prev)?;
                    if node.running(prev)? {
                        let remaining = node.capture_work(prev)?;
                        let all_names: Vec<String> =
                            remaining.into_iter().map(|u| u.name).collect();
                        if !all_names.is_empty() {
                            node.stop_work(prev, &all_names)?;
                        }
                    }
                    node.retire(prev)?;
                }
                remove_exposed_proxy_devices(node.project_name(), &node.name(prev))?;
            }

            Ok(json!({
                "live": p.commit,
                "old": previous,
                "units": units,
            }))
        }
        SplitCutoverPhase::AbortCandidate => {
            let previous = p.previous.clone().or(inventory.live.clone());
            if let Some(prev) = &previous
                && !p.previous_work.is_empty()
            {
                node.thaw_if_frozen(prev)?;
                if node.running(prev)? {
                    node.restore_work(prev, &p.previous_work)?;
                }
            }

            let candidate_exposed = if p.exposed_services.is_empty() {
                node.record(&p.commit)?
                    .map(|r| r.exposed_services)
                    .unwrap_or_default()
            } else {
                p.exposed_services.clone()
            };

            if node.running(&p.commit)? {
                let candidate_units: Vec<String> = candidate_exposed
                    .iter()
                    .map(|s| s.unit_name.clone())
                    .collect();
                if !candidate_units.is_empty() {
                    let _ = node.stop_work(&p.commit, &candidate_units);
                }
            }

            let is_retained_old = p.action == Some(SplitWebAction::Rollback)
                || inventory.old.as_deref() == Some(p.commit.as_str());
            if is_retained_old {
                let _ = remove_exposed_proxy_devices(node.project_name(), &node.name(&p.commit));
                if !node.parked(&p.commit)? {
                    node.thaw_if_frozen(&p.commit)?;
                    node.retire(&p.commit)?;
                }
            } else if inventory.live.as_deref() != Some(p.commit.as_str()) {
                let _ = node.set_autostart(&p.commit, false);
                node.discard(&p.commit)?;
                if let Some(op) = p.operation.as_deref() {
                    let _ = node.discard_seal(op);
                }
            }

            Ok(json!({
                "aborted": true,
                "restored": previous,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use super::*;

    #[test]
    fn split_naming_and_release_stamp_helpers_are_deterministic() {
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        assert_eq!(staging_volume_name(42), "workspace-stage-42");
        assert_eq!(workspace_volume_name(42, sha), "workspace-42-abcdef012345");
        assert_eq!(
            split_proxy_device_name(ExposedServiceKind::Ssr),
            "orbit-split-ssr"
        );
        assert_eq!(
            split_proxy_device_name(ExposedServiceKind::Nightwatch),
            "orbit-split-nightwatch"
        );
        assert_eq!(release_grants(42, sha), "split-svc:42:abcdef012345:");
        assert!(release_grants(42, sha).starts_with(&grant_prefix(42)));
        assert_eq!(grant_instance(&release_grants(42, sha)), Some(42));
        assert_eq!(grant_instance("bulk:42"), None);
        assert_eq!(ORBIT_RELEASE_STAMP_FILE, ".orbit-release");
        assert_eq!(
            format_release_stamp(sha, 42),
            format!("commit={sha}\ninstance_id=42\n")
        );
    }

    /// The Hub names the release that serves, or that none does, and nothing else.
    #[test]
    fn settling_refuses_anything_but_a_commit_or_none() {
        let ctx = crate::executor::tests::ctx();
        let mut params =
            json!({"phase": "settle_grants", "instance_id": 7, "live": "main", "web_peer": null});
        let error = split_worker_cutover(&ctx, &params).unwrap_err();
        assert_eq!(error.message(), "params.live must be a full commit id");
        params["live"] = json!(null);
        params["commit"] = json!("a".repeat(40));
        let error = split_worker_cutover(&ctx, &params).unwrap_err();
        assert!(error.message().contains("commit"), "{error}");
        assert!(!std::path::Path::new(&ctx.roles.state).exists());
    }

    /// Also for a release without any service, whose former release may have had some.
    #[test]
    fn every_prepared_release_unsettles_the_instances_grants() {
        let ctx = crate::executor::tests::ctx();
        let folder = std::path::Path::new(&ctx.roles.state).join("firewall");
        std::fs::create_dir_all(&folder).unwrap();
        let grant = |instance: u64| {
            json!({
                "source": "10.44.0.2", "destination": "10.44.0.1", "port": 20_000 + instance,
                "owners": {format!("split-svc:{instance}:aaaaaaaaaaaa:ssr:10.44.0.2"): "settled"},
            })
        };
        let path = folder.join("grants.json");
        std::fs::write(&path, json!({"grants": [grant(7), grant(70)]}).to_string()).unwrap();
        open_services(&ctx.roles, 7, &"b".repeat(40), &[]).unwrap();
        let held: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let ends = |at: usize| {
            held["grants"][at]["owners"]
                .as_object()
                .unwrap()
                .values()
                .next()
        };
        assert_eq!(
            (ends(0), ends(1)),
            (Some(&json!("unsettled")), Some(&json!("settled")))
        );
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn snapshot_pruning_keeps_live_old_and_candidate_only() {
        let existing = vec![
            "111111111111".to_owned(),
            "222222222222".to_owned(),
            "333333333333".to_owned(),
            "444444444444".to_owned(),
        ];
        assert_eq!(
            snapshots_to_prune(&existing, &["444444444444", "333333333333", "222222222222"]),
            vec!["111111111111".to_owned()]
        );
        assert_eq!(
            snapshots_to_prune(&existing, &["444444444444"]),
            vec![
                "111111111111".to_owned(),
                "222222222222".to_owned(),
                "333333333333".to_owned(),
            ]
        );
    }

    /// A transfer belongs only to the quiesce and restore of a split web transfer, and a restore needs one.
    #[test]
    fn worker_cutover_transfer_is_checked_before_any_work() {
        let sha = "a".repeat(40);
        let cutover = |phase: &str, transfer: Option<&str>| {
            let mut p = json!({"phase": phase, "instance_id": 4, "commit": sha});
            if let Some(t) = transfer {
                p["transfer"] = json!(t);
            }
            check_worker_cutover(&parse::<WorkerCutoverParams>(&p).unwrap())
        };
        cutover("quiesce_previous", None).unwrap();
        cutover("quiesce_previous", Some("op-transfer-1")).unwrap();
        cutover("restore_quiesced", Some("op-transfer-1")).unwrap();
        assert!(cutover("restore_quiesced", None).is_err());
        assert!(cutover("quiesce_previous", Some("../x")).is_err());
        assert!(cutover("activate_candidate", Some("op-transfer-1")).is_err());
        cutover("activate_candidate", None).unwrap();
    }

    /// A split web transfer rebinds only the peer addresses of the worker's services: their units and ports stay.
    #[test]
    fn a_transfer_rebinds_only_peer_addresses() {
        let svc = |listen: [u8; 4], port: u16, web: [u8; 4]| ExposedService {
            kind: ExposedServiceKind::Ssr,
            unit_name: "orbit-process-1-ssr.service".into(),
            listen_ip: Ipv4Addr::from(listen),
            host_port: port,
            container_port: 13_714,
            web_peer_ip: Some(Ipv4Addr::from(web)),
        };
        let current = [svc([192, 168, 6, 10], 20_002, [192, 168, 6, 12])];
        assert!(same_service_ports(
            &current,
            &[svc([10, 8, 0, 10], 20_002, [10, 8, 0, 13])]
        ));
        assert!(!same_service_ports(
            &current,
            &[svc([192, 168, 6, 10], 20_003, [192, 168, 6, 13])]
        ));
        assert!(!same_service_ports(&current, &[]));
        let mut renamed = current[0].clone();
        renamed.unit_name = "orbit-process-2-ssr.service".into();
        assert!(!same_service_ports(&current, &[renamed]));
    }

    #[test]
    fn non_exposed_units_keeps_ssr_and_nightwatch_running_during_quiesce() {
        let work = vec![
            UnitState {
                name: "orbit-schedule-1.timer".into(),
                active: true,
                enabled: true,
            },
            UnitState {
                name: "orbit-process-10-horizon.service".into(),
                active: true,
                enabled: true,
            },
            UnitState {
                name: "orbit-process-11-ssr.service".into(),
                active: true,
                enabled: true,
            },
            UnitState {
                name: "orbit-process-12-nightwatch.service".into(),
                active: true,
                enabled: true,
            },
        ];
        let exposed = vec![
            ExposedService {
                kind: ExposedServiceKind::Ssr,
                unit_name: "orbit-process-11-ssr.service".into(),
                listen_ip: Ipv4Addr::new(10, 44, 0, 10),
                host_port: 20_084,
                container_port: 13_920,
                web_peer_ip: Some(Ipv4Addr::new(10, 44, 0, 12)),
            },
            ExposedService {
                kind: ExposedServiceKind::Nightwatch,
                unit_name: "orbit-process-12-nightwatch.service".into(),
                listen_ip: Ipv4Addr::new(10, 44, 0, 10),
                host_port: 24_084,
                container_port: 2_407,
                web_peer_ip: Some(Ipv4Addr::new(10, 44, 0, 12)),
            },
        ];
        assert_eq!(
            non_exposed_units(&work, &exposed),
            vec![
                "orbit-schedule-1.timer".to_owned(),
                "orbit-process-10-horizon.service".to_owned(),
            ]
        );
    }

    #[test]
    fn rsync_excludes_strip_dev_secrets_and_shared_paths_for_root_and_subdir_apps() {
        let root_excludes = workspace_rsync_excludes("/srv/workspace", &["storage".into()]);
        assert!(root_excludes.contains(&"--exclude=node_modules".to_owned()));
        assert!(root_excludes.contains(&"--exclude=.git".to_owned()));
        assert!(root_excludes.contains(&"--exclude=.env".to_owned()));
        assert!(root_excludes.contains(&"--exclude=/storage".to_owned()));
        assert!(root_excludes.contains(&"--exclude=/bootstrap/cache/*".to_owned()));

        let subdir_excludes = workspace_rsync_excludes(
            "/srv/workspace/apps/web",
            &["apps/web/storage".into(), "uploads".into()],
        );
        assert!(subdir_excludes.contains(&"--exclude=/apps/web/storage".to_owned()));
        assert!(subdir_excludes.contains(&"--exclude=/apps/web/bootstrap/cache/*".to_owned()));
        assert!(subdir_excludes.contains(&"--exclude=/uploads".to_owned()));
    }

    #[test]
    fn stage_sync_python_fallback_excludes_deletes_and_preserves_unchanged_inodes() {
        use std::os::unix::fs::{MetadataExt as _, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        let dst = tmp.path().join("dst");
        std::fs::create_dir_all(src.join("vendor/pkg")).unwrap();
        std::fs::create_dir_all(src.join("node_modules/foo")).unwrap();
        std::fs::create_dir_all(src.join(".git/objects")).unwrap();
        std::fs::create_dir_all(src.join("storage/logs")).unwrap();
        std::fs::create_dir_all(src.join("bootstrap/cache")).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        std::fs::write(src.join("vendor/pkg/lib.php"), "<?php return 1;\n").unwrap();
        std::fs::write(src.join("index.php"), "<?php echo 'v1';\n").unwrap();
        std::fs::write(src.join(".env"), "SECRET=1\n").unwrap();
        std::fs::write(src.join("node_modules/foo/a.js"), "x").unwrap();
        std::fs::write(src.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(src.join("storage/logs/app.log"), "log").unwrap();
        std::fs::write(src.join("bootstrap/cache/config.php"), "cached").unwrap();
        symlink("vendor/pkg/lib.php", src.join("lib-link.php")).unwrap();
        std::fs::write(dst.join("stale.txt"), "remove me").unwrap();

        let excludes = workspace_rsync_excludes("/srv/workspace", &["storage".into()]);
        let run_sync = || {
            let mut cmd = std::process::Command::new("python3");
            cmd.arg("-c").arg(STAGE_SYNC_PYTHON).arg(&src).arg(&dst);
            for ex in &excludes {
                cmd.arg(ex);
            }
            let out = cmd.output().expect("run STAGE_SYNC_PYTHON");
            assert!(
                out.status.success(),
                "STAGE_SYNC_PYTHON failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_sync();
        assert!(dst.join("vendor/pkg/lib.php").exists());
        assert_eq!(
            std::fs::read_to_string(dst.join("index.php")).unwrap(),
            "<?php echo 'v1';\n"
        );
        assert_eq!(
            std::fs::read_link(dst.join("lib-link.php")).unwrap(),
            std::path::PathBuf::from("vendor/pkg/lib.php")
        );
        assert!(!dst.join("stale.txt").exists());
        assert!(!dst.join(".env").exists());
        assert!(!dst.join("node_modules").exists());
        assert!(!dst.join(".git").exists());
        assert!(!dst.join("storage").exists());
        assert!(dst.join("bootstrap/cache").is_dir());
        assert!(!dst.join("bootstrap/cache/config.php").exists());

        // Second sync with only index.php modified must leave vendor/pkg/lib.php's inode untouched.
        let lib_before = std::fs::metadata(dst.join("vendor/pkg/lib.php")).unwrap();
        std::fs::write(src.join("index.php"), "<?php echo 'v2-updated';\n").unwrap();
        run_sync();

        let lib_after = std::fs::metadata(dst.join("vendor/pkg/lib.php")).unwrap();
        assert_eq!(lib_before.ino(), lib_after.ino());
        assert_eq!(lib_before.mtime_nsec(), lib_after.mtime_nsec());
        assert_eq!(
            std::fs::read_to_string(dst.join("index.php")).unwrap(),
            "<?php echo 'v2-updated';\n"
        );
    }

    #[test]
    fn web_post_switch_redelivery_detection_handles_deploy_and_rollback_safely() {
        let c1 = "1111111111111111111111111111111111111111";
        let c2 = "2222222222222222222222222222222222222222";
        let c3 = "3333333333333333333333333333333333333333";

        // Deploy redelivery between route_switch and save_inventory.
        assert!(is_web_post_switch_redelivery(
            SplitWebAction::Deploy,
            "op-2",
            c2,
            Some(c1),
            &Inventory {
                live: Some(c1.into()),
                old: None,
            },
            Some(short(c2)),
            Some("op-2"),
        ));

        // Deploy redelivery after save_inventory (e.g. during retire_previous or after_steps).
        assert!(is_web_post_switch_redelivery(
            SplitWebAction::Deploy,
            "op-2",
            c2,
            Some(c1),
            &Inventory {
                live: Some(c2.into()),
                old: Some(c1.into()),
            },
            Some(short(c2)),
            Some("op-2"),
        ));

        // First deploy (expected_live = None) redelivery after save_inventory.
        assert!(is_web_post_switch_redelivery(
            SplitWebAction::Deploy,
            "op-1",
            c1,
            None,
            &Inventory {
                live: Some(c1.into()),
                old: None,
            },
            Some(short(c1)),
            Some("op-1"),
        ));

        // Different operation must NOT be mistaken for a redelivery.
        assert!(!is_web_post_switch_redelivery(
            SplitWebAction::Deploy,
            "op-999",
            c2,
            Some(c1),
            &Inventory {
                live: Some(c2.into()),
                old: Some(c1.into()),
            },
            Some(short(c2)),
            Some("op-2"),
        ));

        // Unrelated commit must NOT match.
        assert!(!is_web_post_switch_redelivery(
            SplitWebAction::Deploy,
            "op-3",
            c3,
            Some(c1),
            &Inventory {
                live: Some(c2.into()),
                old: Some(c1.into()),
            },
            Some(short(c2)),
            Some("op-3"),
        ));

        // Rollback redelivery both before and after save_inventory.
        assert!(is_web_post_switch_redelivery(
            SplitWebAction::Rollback,
            "op-rb",
            c1,
            Some(c2),
            &Inventory {
                live: Some(c2.into()),
                old: Some(c1.into()),
            },
            Some(short(c1)),
            Some("op-1"),
        ));
        assert!(is_web_post_switch_redelivery(
            SplitWebAction::Rollback,
            "op-rb",
            c1,
            Some(c2),
            &Inventory {
                live: Some(c1.into()),
                old: Some(c2.into()),
            },
            Some(short(c1)),
            Some("op-1"),
        ));

        // Bogus rollback targeting already-live commit with expected_live == commit must fail.
        assert!(!is_web_post_switch_redelivery(
            SplitWebAction::Rollback,
            "op-rb2",
            c1,
            Some(c1),
            &Inventory {
                live: Some(c1.into()),
                old: Some(c2.into()),
            },
            Some(short(c1)),
            Some("op-1"),
        ));
    }

    #[test]
    fn activate_candidate_targets_is_idempotent_and_preserves_retained_old() {
        let c0 = "0000000000000000000000000000000000000000";
        let c1 = "1111111111111111111111111111111111111111";
        let c2 = "2222222222222222222222222222222222222222";

        // Fresh deploy C1 -> C2 with C0 retained as old.
        assert_eq!(
            activate_candidate_targets(
                &Inventory {
                    live: Some(c1.into()),
                    old: Some(c0.into()),
                },
                c2,
                Some(c1),
            ),
            (Some(c1.into()), Some(c0.into()))
        );

        // Redelivery after inventory.json already updated to {live: C2, old: C1}.
        assert_eq!(
            activate_candidate_targets(
                &Inventory {
                    live: Some(c2.into()),
                    old: Some(c1.into()),
                },
                c2,
                Some(c1),
            ),
            (Some(c1.into()), None)
        );
        // Redelivery without requested_previous still resolves previous=C1 and NEVER discards C1.
        assert_eq!(
            activate_candidate_targets(
                &Inventory {
                    live: Some(c2.into()),
                    old: Some(c1.into()),
                },
                c2,
                None,
            ),
            (Some(c1.into()), None)
        );

        // Fresh rollback C2 -> C1 must never mark C1 as previous_old to discard.
        assert_eq!(
            activate_candidate_targets(
                &Inventory {
                    live: Some(c2.into()),
                    old: Some(c1.into()),
                },
                c1,
                Some(c2),
            ),
            (Some(c2.into()), None)
        );
    }
}
