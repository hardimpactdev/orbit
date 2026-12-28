//! An Instance container's root folder on the node, where the agent reads the application log without entering the
//! container. A production Instance's log is in its live release, whose `storage` links into the shared volume the
//! release mounts at `/srv/shared`; the agent reads that volume where the node keeps it.

use super::incus::ExpandedInstance;

use super::super::logs::laravel::Mount;
use super::super::roles::runtime::Flavor;
use super::{Context, SHARED, container_name, in_workspace, incus, live_name, project_of};

/// Where Incus mounts its storage pools.
const POOLS: &str = "/var/lib/incus/storage-pools";

/// Where an Instance's application log is read on the node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRoot {
    /// The container's root folder.
    pub root: String,
    /// The owners whose files a read refuses: the node's `root` and the container's `root` as the node sees it.
    pub forbidden: Vec<u32>,
    /// The shared volume of a production release.
    pub mount: Option<Mount>,
}

/// The log root of Instance `id`: its development container, or the live release of a production Instance with its
/// shared volume. `application` must lie inside the workspace.
pub fn log_root(
    ctx: &Context,
    id: u64,
    application: &str,
    flavor: Flavor,
) -> Result<LogRoot, String> {
    if id == 0 {
        return Err("params.instance_id must be positive".into());
    }
    if !in_workspace(application) {
        return Err("params.application must be inside the workspace".into());
    }
    let (project, name) = match flavor {
        Flavor::Development => (project_of(&ctx.roles, id)?, container_name(id)),
        Flavor::Production => live_name(ctx, id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| {
                format!("instance.release_unavailable: instance {id} has no live release")
            })?,
    };
    let instance =
        incus::read(&project, &name)?.ok_or_else(|| format!("container {name} not found"))?;
    let (root, forbidden) = root_of(&instance, &project, &name)?;
    let mount = match flavor {
        Flavor::Development => None,
        Flavor::Production => Some(shared_mount(&instance, &project, &name)?),
    };
    Ok(LogRoot {
        root,
        forbidden,
        mount,
    })
}

/// A plain Incus name: a pool or a volume.
fn plain(name: &str) -> bool {
    !name.is_empty() && !name.contains(['/', '\0']) && name != ".." && name != "."
}

/// The release's shared volume, as the disk device at `/srv/shared` names it, where the node keeps it.
fn shared_mount(instance: &ExpandedInstance, project: &str, name: &str) -> Result<Mount, String> {
    let device = instance
        .expanded_devices
        .values()
        .find(|device| {
            device.get("type").map(String::as_str) == Some("disk")
                && device.get("path").map(String::as_str) == Some(SHARED)
        })
        .ok_or_else(|| format!("container {name} mounts no shared volume"))?;
    let (Some(pool), Some(volume)) = (
        device.get("pool").filter(|p| plain(p)),
        device.get("source").filter(|v| plain(v)),
    ) else {
        return Err(format!("container {name} has an invalid shared volume"));
    };
    Ok(Mount {
        at: SHARED.into(),
        host: custom_volume(pool, project, volume),
    })
}

/// Where the node keeps custom volume `volume` of `project` while an Instance mounts it.
pub(super) fn custom_volume(pool: &str, project: &str, volume: &str) -> String {
    format!("{POOLS}/{pool}/custom/{project}_{volume}")
}

/// The root folder of container `name` on the node, where the agent reaches files and sockets inside it.
pub(super) fn container_root(project: &str, name: &str) -> Result<String, String> {
    let instance =
        incus::read(project, name)?.ok_or_else(|| format!("container {name} not found"))?;
    root_of(&instance, project, name).map(|(root, _)| root)
}

fn root_of(
    instance: &ExpandedInstance,
    project: &str,
    name: &str,
) -> Result<(String, Vec<u32>), String> {
    let pool = instance
        .expanded_devices
        .get("root")
        .and_then(|disk| disk.get("pool"))
        .filter(|p| plain(p))
        .ok_or_else(|| format!("container {name} has no root pool"))?;
    let mut forbidden = vec![0];
    if let Some(host) = root_host_uid(instance)? {
        forbidden.push(host);
    }
    Ok((
        format!("{POOLS}/{pool}/containers/{project}_{name}/rootfs"),
        forbidden,
    ))
}

/// One range of an Incus ID map, as Incus records it in `volatile.last_state.idmap`.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Range {
    isuid: bool,
    hostid: u32,
    nsid: u32,
}

/// The node's uid of the container's `root`, from its recorded ID map; `None` on idmapped mounts, which record none.
fn root_host_uid(instance: &ExpandedInstance) -> Result<Option<u32>, String> {
    let text = instance
        .config
        .get("volatile.last_state.idmap")
        .map(String::as_str)
        .unwrap_or("[]");
    let ranges: Vec<Range> =
        serde_json::from_str(text).map_err(|e| format!("invalid idmap: {e}"))?;
    Ok(ranges
        .iter()
        .find(|r| r.isuid && r.nsid == 0)
        .map(|r| r.hostid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn fixture(value: Value) -> ExpandedInstance {
        serde_json::from_value(value).expect("Instance fixture")
    }

    #[test]
    fn the_root_lies_in_the_pool_and_both_roots_are_forbidden() {
        let instance = json!({
            "expanded_devices": {"root": {"pool": "orbit-instances"}},
            "config": {"volatile.last_state.idmap": "[{\"Isuid\":true,\"Isgid\":false,\"Hostid\":1065536,\"Nsid\":0,\"Maprange\":65536},{\"Isuid\":false,\"Isgid\":true,\"Hostid\":1065536,\"Nsid\":0,\"Maprange\":65536}]"}
        });
        assert_eq!(
            root_of(&fixture(instance), "orbit-instances", "instance-7").unwrap(),
            (
                "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-7/rootfs".into(),
                vec![0, 1_065_536]
            )
        );
        let unmapped = json!({"expanded_devices": {"root": {"pool": "p"}}, "config": {}});
        assert_eq!(
            root_of(&fixture(unmapped), "x", "instance-1").unwrap().1,
            vec![0]
        );
        let bad = json!({"expanded_devices": {"root": {"pool": "../etc"}}});
        assert!(root_of(&fixture(bad), "x", "instance-1").is_err());
    }

    /// A production release's log root carries its shared volume where Incus keeps it on the node.
    #[test]
    fn the_shared_volume_lies_in_the_pool_of_the_releases_project() {
        let release = json!({"expanded_devices": {
            "root": {"type": "disk", "path": "/", "pool": "orbit-releases"},
            "shared": {"type": "disk", "path": "/srv/shared", "pool": "orbit-releases", "source": "instance-4-shared"},
        }});
        assert_eq!(
            shared_mount(&fixture(release), "orbit-releases", "instance-4-0123456789ab").unwrap(),
            Mount {
                at: "/srv/shared".into(),
                host: "/var/lib/incus/storage-pools/orbit-releases/custom/orbit-releases_instance-4-shared".into(),
            }
        );
        let none =
            json!({"expanded_devices": {"root": {"type": "disk", "path": "/", "pool": "p"}}});
        assert!(shared_mount(&fixture(none), "p", "instance-4-x").is_err());
        let bad = json!({"expanded_devices": {"shared": {"type": "disk", "path": "/srv/shared", "pool": "p", "source": "../x"}}});
        assert!(shared_mount(&fixture(bad), "p", "instance-4-x").is_err());
    }
}
