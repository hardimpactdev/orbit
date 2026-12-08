//! Import an Incus backup and configure a stopped container as a development seed.

use std::{collections::BTreeMap, fs::File, time::Instant};

use serde::{Deserialize, Serialize};

use crate::{api::API_FAILED, exec::encoded, resources, Failure, NodeSystem};

/// The instance property that binds a prepared container to its backup.
pub const SEED_ARCHIVE_KEY: &str = "user.orbit.seed-archive";

/// The target of an Incus container backup import.
#[derive(Debug)]
pub struct BackupTarget<'a> {
    /// Incus project that owns the imported container.
    pub project: &'a str,
    /// Name assigned independently of the name in the archive.
    pub name: &'a str,
    /// Pool that receives the root volume.
    pub pool: &'a str,
}

impl NodeSystem {
    /// Imports a backup using the receiving pool and container name.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive cannot be streamed or Incus cannot restore it.
    pub fn import_backup(&self, target: &BackupTarget<'_>, file: &File) -> Result<(), Failure> {
        resources(&[target.project, target.name, target.pool])?;
        let size = file
            .metadata()
            .map_err(|e| Failure::new(API_FAILED, e.to_string()))?
            .len();
        let path = format!("/1.0/instances?project={}", encoded(target.project));
        let headers = format!(
            "Content-Type: application/octet-stream\r\nX-Incus-pool: {}\r\nX-Incus-name: {}\r\n",
            target.pool, target.name
        );
        self.upload_backup(&path, &headers, size, file)
    }

    /// Applies this node's settings and default profile before a restored container starts.
    ///
    /// A matching archive ID makes the update safe to repeat after an interrupted create.
    ///
    /// # Errors
    ///
    /// Returns an error if the restored instance is not a stopped container with only a root disk,
    /// if it already belongs to a different archive, or if Incus rejects the change.
    pub fn prepare_seed(
        &self,
        project: &str,
        name: &str,
        archive_id: &str,
        mut settings: BTreeMap<String, String>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[project, name])?;
        let server = self.until(deadline);
        let path = format!(
            "/1.0/instances/{}?project={}",
            encoded(name),
            encoded(project)
        );
        let (metadata, etag) = server.get(&path)?.ok_or_else(|| {
            Failure::new(
                "incus.instance_missing",
                "the restored container is missing",
            )
        })?;
        let seed: Seed = serde_json::from_value(metadata)
            .map_err(|_| Failure::new(API_FAILED, "invalid restored container metadata"))?;
        if let Some(adopted) = seed.config.get(SEED_ARCHIVE_KEY) {
            return if adopted == archive_id {
                Ok(())
            } else {
                Err(Failure::new(
                    "instance.seed_archive_mismatch",
                    "the container belongs to another archive",
                ))
            };
        }
        let root_only = seed.devices.len() == 1
            && seed.devices.get("root").is_some_and(|root| {
                root.get("type").is_some_and(|kind| kind == "disk")
                    && root.get("path").is_some_and(|path| path == "/")
                    && root.get("source").is_none_or(String::is_empty)
            });
        if seed.kind != "container" || seed.status != "Stopped" || !root_only {
            return Err(Failure::new(
                "instance.seed_archive_shape",
                "a seed archive must restore a stopped container with only its root disk",
            ));
        }
        // Incus needs the current disk ownership map to apply the new isolated map at first boot.
        for key in [
            "volatile.last_state.idmap",
            "volatile.uuid",
            "volatile.uuid.generation",
        ] {
            if let Some(value) = seed.config.get(key) {
                settings.insert(key.into(), value.clone());
            }
        }
        settings.insert(SEED_ARCHIVE_KEY.into(), archive_id.into());
        let update = SeedUpdate {
            profiles: ["default"],
            config: settings,
            devices: seed.devices,
            ephemeral: false,
        };
        let body = serde_json::to_value(update)
            .map_err(|_| Failure::new(API_FAILED, "cannot encode seed configuration"))?;
        server.change("PUT", &path, Some(&body), etag.as_deref())
    }
}

#[derive(Debug, Deserialize)]
struct Seed {
    #[serde(rename = "type")]
    kind: String,
    status: String,
    config: BTreeMap<String, String>,
    devices: BTreeMap<String, BTreeMap<String, String>>,
}

#[derive(Debug, Serialize)]
struct SeedUpdate {
    profiles: [&'static str; 1],
    config: BTreeMap<String, String>,
    devices: BTreeMap<String, BTreeMap<String, String>>,
    ephemeral: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use serde_json::json;

    const INSTANCE: &str = "/1.0/instances/instance-19?project=orbit";

    #[test]
    fn a_seed_keeps_its_root_and_disk_idmap_but_replaces_its_start_settings_once() {
        let fake = crate::fake::Fake::new();
        let initial = json!({
            "name": "instance-19", "type": "container", "status": "Stopped",
            "profiles": ["old"], "ephemeral": true,
            "config": {
                "boot.autostart": "true", "raw.lxc": "stale", "volatile.last_state.idmap": "old disk map",
                "volatile.idmap.base": "old base", "volatile.idmap.next": "old next"
            },
            "devices": {"root": {"type": "disk", "path": "/", "pool": "local"}}
        });
        fake.insert(INSTANCE, initial.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let incus = NodeSystem::new(fake.socket(), deadline);
        let settings = BTreeMap::from([("security.idmap.isolated".into(), "true".into())]);
        incus
            .prepare_seed("orbit", "instance-19", "abc", settings.clone(), deadline)
            .unwrap();
        incus
            .prepare_seed("orbit", "instance-19", "abc", settings.clone(), deadline)
            .unwrap();
        let wrong = incus
            .prepare_seed("orbit", "instance-19", "xyz", settings, deadline)
            .unwrap_err();
        assert_eq!(wrong.code, "instance.seed_archive_mismatch");

        let calls = fake.calls();
        let updates: Vec<_> = calls.iter().filter(|call| call.method == "PUT").collect();
        assert_eq!(updates.len(), 1);
        assert!(updates[0].if_match.is_some());
        assert_eq!(updates[0].body["devices"], initial["devices"]);
        assert_eq!(updates[0].body["profiles"], json!(["default"]));
        assert_eq!(updates[0].body["ephemeral"], false);
        assert_eq!(
            updates[0].body["config"],
            json!({
                "user.orbit.seed-archive": "abc",
                "security.idmap.isolated": "true",
                "volatile.last_state.idmap": "old disk map"
            })
        );
    }

    #[test]
    fn a_seed_with_a_foreign_mount_is_refused_before_any_change() {
        let fake = crate::fake::Fake::new();
        fake.insert(
            INSTANCE,
            json!({
                "name": "instance-19", "type": "container", "status": "Stopped", "config": {},
                "devices": {
                    "root": {"type": "disk", "path": "/", "pool": "local"},
                    "runtime": {"type": "disk", "path": "/opt/orbit-runtime", "source": "/other"}
                }
            }),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let incus = NodeSystem::new(fake.socket(), deadline);
        let error = incus
            .prepare_seed("orbit", "instance-19", "abc", BTreeMap::new(), deadline)
            .unwrap_err();
        assert_eq!(error.code, "instance.seed_archive_shape");
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(fake.calls()[0].method, "GET");
    }
}
