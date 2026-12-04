//! Initialize one stopped container from an explicitly pinned local image.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{Failure, NAME, connect, input};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    socket: Option<String>,
    project: String,
    name: String,
    fingerprint: String,
    profiles: Vec<String>,
    root: Root,
    nic: Option<Nic>,
    identity: String,
    timeout_ms: u64,
    #[serde(default)]
    config: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Root {
    device: String,
    pool: String,
    size: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Nic {
    device: String,
    network: String,
    address: Ipv4Addr,
    acls: Vec<String>,
}

const IDENTITY: &str = "user.creation_identity";

fn invalid() -> Failure {
    Failure::new(
        "incus.input_invalid",
        "invalid local image container request",
    )
}

fn conflict() -> Failure {
    Failure::new(
        "incus.creation_conflict",
        "the container does not match the admitted image or identity",
    )
}

/// Initialize a stopped, non-ephemeral container from a local pinned image.
///
/// # Errors
/// Refuses malformed names, a missing image, an unrelated existing container, or a failed read-back.
#[expect(clippy::too_many_lines, reason = "Launch validates the image, conditionally creates the instance, and verifies its state under one budget")]
pub fn instance_launch(raw: &Value) -> Result<u32, Failure> {
    let order: Input = input(raw)?;
    crate::instance::validate_target(
        None,
        None,
        &order.project,
        &order.name,
        order.timeout_ms.div_ceil(1_000),
    )?;
    let names = [
        &order.project,
        &order.name,
        &order.root.device,
        &order.root.pool,
    ];
    if !crate::image::full_fingerprint(&order.fingerprint)
        || order.profiles.len() > 16
        || order.profiles.iter().any(|name| !NAME.is_match(name))
        || !NAME.is_match(&order.identity)
        || order
            .root
            .size
            .as_deref()
            .is_some_and(|size| !crate::instance::admitted("limits.memory", size))
        || order
            .config
            .iter()
            .any(|(key, value)| !crate::instance::admitted(key, value))
    {
        return Err(invalid());
    }
    let mut devices = Map::new();
    let mut root = json!({"type": "disk", "path": "/", "pool": order.root.pool});
    if let Some(size) = &order.root.size {
        root["size"] = json!(size);
    }
    devices.insert(order.root.device.clone(), root);
    if let Some(nic) = &order.nic {
        if nic.device == order.root.device
            || !NAME.is_match(&nic.device)
            || !NAME.is_match(&nic.network)
            || nic.address.is_unspecified()
            || nic.acls.is_empty()
            || nic.acls.len() > 16
            || nic.acls.iter().any(|acl| !NAME.is_match(acl))
        {
            return Err(invalid());
        }
        devices.insert(
            nic.device.clone(),
            json!({
                "type": "nic", "network": nic.network, "ipv4.address": nic.address,
                "security.acls": nic.acls.join(","),
                "security.acls.default.egress.action": "reject",
                "security.acls.default.ingress.action": "reject",
                "security.ipv4_filtering": "true", "security.mac_filtering": "true",
            }),
        );
    }
    let client = connect(
        order.socket.as_deref(),
        order.timeout_ms,
        &names.map(String::as_str),
    )?;
    let path = format!("/1.0/instances/{}?project={}", order.name, order.project);
    let mut config = order.config;
    config.insert("security.idmap.isolated".to_owned(), "true".to_owned());
    config.insert(IDENTITY.to_owned(), order.identity);
    let profiles = json!(order.profiles);
    let matches = |instance: &Value| {
        instance["name"] == order.name
            && instance["type"] == "container"
            && instance["status"] == "Stopped"
            && instance["ephemeral"] == false
            && instance["config"]["volatile.base_image"] == order.fingerprint
            && instance["profiles"] == profiles
            && config
                .iter()
                .all(|(key, value)| instance["config"][key] == *value)
            && instance["config"].as_object().is_some_and(|current| {
                current.keys().all(|key| {
                    key.starts_with("volatile.")
                        || key.starts_with("image.")
                        || config.contains_key(key)
                })
            })
            && instance["devices"].as_object() == Some(&devices)
    };
    if let Some((existing, _)) = client.get(&path)? {
        return if matches(&existing) {
            Ok(0)
        } else {
            Err(conflict())
        };
    }
    let image = format!(
        "/1.0/images/{}?project={}",
        order.fingerprint, order.project
    );
    if !client.get(&image)?.is_some_and(|(image, _)| {
        image["fingerprint"] == order.fingerprint && image["type"] == "container"
    }) {
        return Err(Failure::new(
            "incus.image_missing",
            "the admitted local container image is missing",
        ));
    }
    let collection = format!("/1.0/instances?project={}", order.project);
    client.change(
        "POST",
        &collection,
        Some(&json!({
            "name": order.name, "type": "container", "ephemeral": false, "start": false,
            "profiles": profiles, "config": config, "devices": devices,
            "source": {"type": "image", "fingerprint": order.fingerprint},
        })),
        None,
    )?;
    match client.get(&path)? {
        Some((made, _)) if matches(&made) => Ok(1),
        _ => Err(conflict()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Fake;

    const FINGERPRINT: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const TARGET: &str = "/1.0/instances/guest?project=dev";

    fn order(fake: &Fake) -> Value {
        json!({
            "socket": fake.socket(), "project": "dev", "name": "guest", "fingerprint": FINGERPRINT,
            "profiles": ["default"], "identity": "admitted-17", "timeout_ms": 5000,
            "root": {"device": "root", "pool": "private", "size": null},
            "nic": {"device": "eth0", "network": "bridge", "address": "192.0.2.3", "acls": ["public", "private"]},
            "config": {"limits.cpu": "2"},
        })
    }

    #[test]
    fn image_launch_creates_the_stopped_container_once() {
        let fake = Fake::new();
        fake.insert(
            &format!("/1.0/images/{FINGERPRINT}?project=dev"),
            json!({"type": "container", "fingerprint": FINGERPRINT}),
        );
        let order = order(&fake);
        assert_eq!(instance_launch(&order), Ok(1));
        assert_eq!(instance_launch(&order), Ok(0));
        let saved = fake.doc(TARGET).expect("stored");
        assert_eq!(saved["status"], "Stopped");
        assert_eq!(saved["devices"]["eth0"]["security.acls"], "public,private");
        assert_eq!(saved["config"][IDENTITY], "admitted-17");
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.method == "POST")
                .count(),
            1
        );
    }

    #[test]
    fn launch_refuses_a_privileged_config_and_an_unrelated_existing_container() {
        let fake = Fake::new();
        let mut order = order(&fake);
        order["config"]["security.privileged"] = json!("true");
        assert_eq!(
            instance_launch(&order).unwrap_err().code,
            "incus.input_invalid"
        );
        assert_eq!(fake.calls(), []);
        fake.insert(
            TARGET,
            json!({"name": "guest", "status": "Stopped", "type": "container"}),
        );
        assert_eq!(
            instance_launch(&self::order(&fake)).unwrap_err().code,
            "incus.creation_conflict"
        );
        assert_eq!(fake.calls()[0].method, "GET");
    }

    #[test]
    fn launch_refuses_existing_device_and_security_drift() {
        let fake = Fake::new();
        fake.insert(
            &format!("/1.0/images/{FINGERPRINT}?project=dev"),
            json!({"type": "container", "fingerprint": FINGERPRINT}),
        );
        let order = order(&fake);
        assert_eq!(instance_launch(&order), Ok(1));
        let mut saved = fake.doc(TARGET).expect("stored");
        saved["devices"]["root"]["source"] = json!("/var/lib/unrelated");
        fake.insert(TARGET, saved);
        assert_eq!(
            instance_launch(&order).unwrap_err().code,
            "incus.creation_conflict"
        );
        let mut saved = fake.doc(TARGET).expect("stored");
        saved["devices"]["root"]
            .as_object_mut()
            .unwrap()
            .remove("source");
        saved["config"]["security.privileged"] = json!("true");
        fake.insert(TARGET, saved);
        assert_eq!(
            instance_launch(&order).unwrap_err().code,
            "incus.creation_conflict"
        );
    }
}
