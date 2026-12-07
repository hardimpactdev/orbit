//! The Instance containers whose agent runs the host's binary: running containers that mount the
//! host's runtime folder read-only at the same path (README.md, "The runtime folder"). After a flip of `current`
//! the host restarts their agent unit too.
//!
//! Ported from the old agent's `commands/agent_services.rs` (`containers_with`), which finds the
//! Docker containers that run the installed binary through a read-only bind mount, so a pin
//! replacement restarts them. Here the containers are Incus Instances and the mount is the profile's
//! `runtime` disk device.

use std::io;

use serde_json::Value;

/// The running containers in `listing` (`incus list --format json`) that mount `root` read-only at
/// `root`. A container without that mount does not run the host's agent and is left out.
pub fn mounting(listing: &str, root: &str) -> io::Result<Vec<String>> {
    let instances: Value = serde_json::from_str(listing)
        .map_err(|_| io::Error::other("invalid Incus instance listing"))?;
    let instances = instances
        .as_array()
        .ok_or_else(|| io::Error::other("invalid Incus instance listing"))?;
    let mut names = Vec::new();
    for instance in instances {
        let name = instance["name"]
            .as_str()
            .filter(|n| !n.is_empty() && !n.starts_with('-'))
            .ok_or_else(|| io::Error::other("an Incus instance has no valid name"))?;
        if instance["status"] != "Running" {
            continue;
        }
        let mounts = instance["expanded_devices"]
            .as_object()
            .is_some_and(|devices| {
                devices.values().any(|device| {
                    device["type"] == "disk"
                        && device["source"] == root
                        && device["path"] == root
                        && device["readonly"] == "true"
                })
            });
        if mounts {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ROOT: &str = "/opt/orbit-runtime";

    fn instance(name: &str, status: &str, device: Value) -> Value {
        json!({"name": name, "status": status, "expanded_devices": {"root": {"type": "disk", "path": "/", "pool": "p"}, "runtime": device}})
    }

    #[test]
    fn finds_only_running_containers_with_the_read_only_runtime_mount() {
        let mount = json!({"type": "disk", "source": ROOT, "path": ROOT, "readonly": "true"});
        let listing = json!([
            instance("instance-1", "Running", mount.clone()),
            instance("instance-2", "Stopped", mount.clone()),
            instance(
                "instance-3",
                "Running",
                json!({"type": "disk", "source": ROOT, "path": ROOT})
            ),
            instance(
                "instance-4",
                "Running",
                json!({"type": "disk", "source": ROOT, "path": ROOT, "readonly": "false"})
            ),
            instance(
                "instance-5",
                "Running",
                json!({"type": "disk", "source": "/opt/other", "path": ROOT, "readonly": "true"})
            ),
            instance(
                "instance-6",
                "Running",
                json!({"type": "nic", "network": "br"})
            ),
            instance("instance-7", "Frozen", mount.clone()),
        ]);
        assert_eq!(
            mounting(&listing.to_string(), ROOT).unwrap(),
            ["instance-1"]
        );
    }

    #[test]
    fn refuses_a_listing_it_cannot_read() {
        assert!(mounting("not json", ROOT).is_err());
        assert!(mounting("{}", ROOT).is_err());
        assert!(mounting(&json!([{"status": "Running"}]).to_string(), ROOT).is_err());
        assert!(
            mounting(
                &json!([{"name": "--all", "status": "Running"}]).to_string(),
                ROOT
            )
            .is_err()
        );
        assert_eq!(mounting("[]", ROOT).unwrap(), Vec::<String>::new());
    }
}
