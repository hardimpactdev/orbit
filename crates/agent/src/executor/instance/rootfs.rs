//! An Instance container's root folder on the node, where the agent reads the application log without entering the
//! container.

use serde_json::Value;

use super::{Context, container_name, idmap, in_workspace, incus, project};

/// Where Incus mounts its storage pools.
const POOLS: &str = "/var/lib/incus/storage-pools";

/// The container root of Instance `id` and the owners whose files a log read refuses: the node's `root` and the
/// container's `root` as the node sees it. `application` must lie inside the workspace.
pub fn container_root(
    ctx: &Context,
    id: u64,
    application: &str,
) -> Result<(String, Vec<u32>), String> {
    if id == 0 {
        return Err("params.instance_id must be positive".into());
    }
    if !in_workspace(application) {
        return Err("params.application must be inside the workspace".into());
    }
    let project = project(&ctx.roles);
    let name = container_name(id);
    let instance = incus::query(&incus::instance_path(&project, &name))?
        .ok_or_else(|| format!("container {name} not found"))?;
    root_of(&instance, &project, &name)
}

fn root_of(instance: &Value, project: &str, name: &str) -> Result<(String, Vec<u32>), String> {
    let pool = instance
        .pointer("/expanded_devices/root/pool")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty() && !p.contains(['/', '\0']) && *p != "..")
        .ok_or_else(|| format!("container {name} has no root pool"))?;
    let mut forbidden = vec![0];
    if let Some(host) = idmap(instance)?
        .iter()
        .find(|r| r.isuid && r.nsid == 0)
        .map(|r| r.hostid)
    {
        forbidden.push(host);
    }
    Ok((
        format!("{POOLS}/{pool}/containers/{project}_{name}/rootfs"),
        forbidden,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_root_lies_in_the_pool_and_both_roots_are_forbidden() {
        let instance = json!({
            "expanded_devices": {"root": {"pool": "orbit-instances"}},
            "config": {"volatile.last_state.idmap": "[{\"Isuid\":true,\"Isgid\":false,\"Hostid\":1065536,\"Nsid\":0,\"Maprange\":65536},{\"Isuid\":false,\"Isgid\":true,\"Hostid\":1065536,\"Nsid\":0,\"Maprange\":65536}]"}
        });
        assert_eq!(
            root_of(&instance, "orbit-instances", "instance-7").unwrap(),
            (
                "/var/lib/incus/storage-pools/orbit-instances/containers/orbit-instances_instance-7/rootfs".into(),
                vec![0, 1_065_536]
            )
        );
        let unmapped = json!({"expanded_devices": {"root": {"pool": "p"}}, "config": {}});
        assert_eq!(root_of(&unmapped, "x", "instance-1").unwrap().1, vec![0]);
        let bad = json!({"expanded_devices": {"root": {"pool": "../etc"}}});
        assert!(root_of(&bad, "x", "instance-1").is_err());
    }
}
