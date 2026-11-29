//! The ZFS dataset repair of a refused delete (`repair_datasets` on `incus.instance.ensure` and `incus.volume.ensure`): Incus
//! refuses to delete an instance or a volume whose dataset, or one of whose snapshots, went outside its view. The repair gives
//! back each missing one, empty, so Incus can delete them. It never destroys a dataset: the delete that follows is Incus's.
//!
//! Every `zfs` call is fixed here: `zfs list`, `zfs create -o mountpoint=legacy -o canmount=noauto` and `zfs snapshot`, each
//! name built from the pool's `zfs.pool_name`, the kind, the project, the name and the snapshot names Incus lists.

use std::collections::BTreeSet;
use std::process::Command;

use serde_json::Value;

use crate::api::NodeSystem;
use crate::Failure;

/// The code for a name another dataset holds, so the repair would act on a dataset that is not the resource's.
pub(crate) const TAKEN: &str = "incus.dataset_taken";
/// The code for a repair that could not run: a `zfs` call failed, or Incus answered a pool or name it cannot be built from.
pub(crate) const FAILED: &str = "incus.dataset_repair_failed";

const TIMEOUT: &str = "/usr/bin/timeout";
const ZFS: &str = "/usr/sbin/zfs";

/// The `zfs` calls of the repair, so tests run it against a fake.
pub(crate) trait Zfs {
    /// Runs `zfs` with these arguments within `seconds`, and answers its standard output or why it failed.
    fn run(&self, seconds: u64, args: &[&str]) -> Result<String, String>;
}

/// The Node's own `zfs`, each call under `timeout`.
pub(crate) struct NodeZfs;

impl Zfs for NodeZfs {
    fn run(&self, seconds: u64, args: &[&str]) -> Result<String, String> {
        let output = Command::new(TIMEOUT)
            .args(["--signal=KILL", &seconds.to_string(), ZFS])
            .args(args)
            .output()
            .map_err(|error| format!("{ZFS}: {error}"))?;
        if output.status.success() {
            String::from_utf8(output.stdout).map_err(|_| format!("{ZFS} {}: an answer that is not UTF-8", args.join(" ")))
        } else {
            Err(format!("{ZFS} {}: {} {}", args.join(" "), output.status, String::from_utf8_lossy(&output.stderr).trim()))
        }
    }
}

/// What the repair gives back: one Incus resource's dataset and its snapshots.
pub(crate) struct Resource<'a> {
    /// The storage pool's name in Incus.
    pub pool: &'a str,
    /// Incus's dataset folder for the kind: `containers` or `custom`.
    pub kind: &'a str,
    pub project: &'a str,
    pub name: &'a str,
    /// The resource's snapshot names, as Incus lists them.
    pub snapshots: &'a [String],
}

/// Gives back each missing dataset of the resource and of its snapshots, empty, and answers how many it made. `None` when the
/// pool is not a ZFS pool, so there is nothing to repair. A name that another dataset holds refuses [`TAKEN`] before or
/// instead of the write.
pub(crate) fn repair(incus: &NodeSystem, zfs: &dyn Zfs, resource: &Resource<'_>) -> Result<Option<u32>, Failure> {
    let url = format!("/1.0/storage-pools/{}", resource.pool);
    let (pool, _) = incus.get(&url)?.ok_or_else(|| Failure::new(FAILED, format!("{url} is missing")))?;
    if pool["driver"] != "zfs" {
        return Ok(None);
    }
    let root = pool["config"]["zfs.pool_name"]
        .as_str()
        .filter(|root| root.split('/').all(component))
        .ok_or_else(|| Failure::new(FAILED, format!("{url}: a zfs.pool_name that is not a plain dataset name")))?;
    if let Some(snapshot) = resource.snapshots.iter().find(|snapshot| !component(snapshot)) {
        return Err(Failure::new(FAILED, format!("{snapshot:?} cannot be a ZFS snapshot name")));
    }
    // Incus names a resource's dataset `<project>_<name>`, and only `<name>` in the default project.
    let own = if resource.project == "default" { resource.name.to_owned() } else { format!("{}_{}", resource.project, resource.name) };
    let dataset = format!("{root}/{}/{own}", resource.kind);
    let wanted: Vec<String> = std::iter::once(dataset.clone())
        .chain(resource.snapshots.iter().map(|snapshot| format!("{dataset}@snapshot-{snapshot}")))
        .collect();
    let call = |args: &[&str]| zfs.run(incus.seconds_left(), args);
    let listed = call(&["list", "-H", "-o", "name", "-t", "all", "-r", root]).map_err(|detail| Failure::new(FAILED, detail))?;
    let listed: BTreeSet<&str> = listed.lines().collect();
    let missing: Vec<&String> = wanted.iter().filter(|name| !listed.contains(name.as_str())).collect();
    let held = |name: &str| call(&["list", "-H", "-o", "name", "-t", "all", name]).is_ok();
    if let Some(name) = missing.iter().find(|name| held(name)) {
        return Err(Failure::new(TAKEN, format!("{name} is held outside the pool's listing")));
    }
    for name in &missing {
        let made = if name.contains('@') {
            call(&["snapshot", name])
        } else {
            call(&["create", "-o", "mountpoint=legacy", "-o", "canmount=noauto", name])
        };
        if let Err(detail) = made {
            return Err(if held(name) { Failure::new(TAKEN, format!("{name} was made by another writer")) } else { Failure::new(FAILED, detail) });
        }
    }
    Ok(Some(u32::try_from(missing.len()).unwrap_or(u32::MAX)))
}

/// One part of a ZFS name this repair builds: letters, digits, `-`, `_`, `.` and `:`, never `.`, `..` or a leading `-`.
fn component(part: &str) -> bool {
    !part.is_empty()
        && !matches!(part, "." | "..")
        && !part.starts_with('-')
        && part.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_.:".contains(&byte))
}

/// Whether a failed delete is one Incus refused, which a repair may lift: not a deadline, after which Incus may still act.
pub(crate) fn refused(failure: &Failure) -> bool {
    failure.code != crate::api::TIMEOUT
}

/// The snapshot names in one list answer of URLs `<prefix><name>`, each followed by exactly `?project=<project>` or by
/// nothing: Incus adds the project to an instance's snapshot URLs and not to a custom volume's. `None` for an entry outside
/// that shape or a name that cannot be one path part; the repair's ZFS name check then refuses any other character.
pub(crate) fn listed_names(list: &Value, prefix: &str, project: &str) -> Option<Vec<String>> {
    let suffix = format!("?project={project}");
    let name = |url: &str| {
        let rest = url.strip_prefix(prefix)?;
        let name = rest.strip_suffix(suffix.as_str()).unwrap_or(rest);
        (!matches!(name, "" | "." | "..") && !name.contains(['/', '?'])).then(|| name.to_owned())
    };
    match list {
        Value::Null => Some(Vec::new()),
        Value::Array(urls) => urls.iter().map(|url| name(url.as_str()?)).collect(),
        _ => None,
    }
}
