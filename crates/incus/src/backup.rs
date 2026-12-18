//! Incus backup import, seed staging and export over the local socket.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, Read, Write};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::api::{Answer, API_FAILED};
use crate::device::{root_disk, DeviceMap};
use crate::exec::{encoded, names};
use crate::files::{read_response, transfer};
use crate::{read, resources, snapshot, Failure, FilePath, Local, NodeSystem, SnapshotSource};

/// The instance property that binds a prepared container to its backup.
const SEED_ARCHIVE_KEY: &str = "user.orbit.seed-archive";

/// The destination instance and pool for a backup import or cross-pool snapshot copy.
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
        let size = file
            .metadata()
            .map_err(|e| Failure::new(API_FAILED, e.to_string()))?
            .len();
        self.import_backup_from(target, file, size)
    }

    /// Imports an instance backup of `size` bytes read from `content`, such as one part of a larger file.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive cannot be streamed or Incus cannot restore it.
    pub fn import_backup_from(
        &self,
        target: &BackupTarget<'_>,
        content: impl Read,
        size: u64,
    ) -> Result<(), Failure> {
        resources(&[target.project, target.name, target.pool])?;
        let path = format!("/1.0/instances?project={}", encoded(target.project));
        let headers = format!(
            "Content-Type: application/octet-stream\r\nX-Incus-pool: {}\r\nX-Incus-name: {}\r\n",
            target.pool, target.name
        );
        self.upload_backup(&path, &headers, size, content)
    }

    /// Imports a custom volume backup of `size` bytes read from `content` as volume `target.name` on `target.pool`.
    ///
    /// # Errors
    ///
    /// Returns an error if the archive cannot be streamed or Incus cannot restore it.
    pub fn import_volume_backup(
        &self,
        target: &BackupTarget<'_>,
        content: impl Read,
        size: u64,
    ) -> Result<(), Failure> {
        resources(&[target.project, target.name, target.pool])?;
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            encoded(target.pool),
            encoded(target.project)
        );
        let headers = format!(
            "Content-Type: application/octet-stream\r\nX-Incus-name: {}\r\n",
            target.name
        );
        self.upload_backup(&path, &headers, size, content)
    }

    /// Clears source-managed files and applies this node's settings before a restored container starts.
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
        source_files: &[&str],
    ) -> Result<(), Failure> {
        resources(&[project, name])?;
        let source_files = source_files
            .iter()
            .map(|path| FilePath::new(project, name, path))
            .collect::<Result<Vec<_>, _>>()?;
        let path = format!(
            "/1.0/instances/{}?project={}",
            encoded(name),
            encoded(project)
        );
        let (metadata, etag) = self.get(&path)?.ok_or_else(|| {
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
        let local = Local {
            server: self.clone(),
        };
        for path in source_files {
            local.delete_file(path, self.deadline())?;
        }
        // The import already allocates the destination ID map. Incus also needs the disk's
        // recorded ownership map for the first boot and refuses deletion of its volatile keys.
        for key in [
            "volatile.idmap.base",
            "volatile.idmap.current",
            "volatile.idmap.next",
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
        self.change("PUT", &path, Some(&body), etag.as_deref())
    }
}

#[derive(Debug, Deserialize)]
struct Seed {
    #[serde(rename = "type")]
    kind: String,
    status: String,
    config: BTreeMap<String, String>,
    devices: DeviceMap,
}

#[derive(Debug, Serialize)]
struct SeedUpdate {
    profiles: [&'static str; 1],
    config: BTreeMap<String, String>,
    devices: DeviceMap,
    ephemeral: bool,
}

#[derive(Deserialize)]
struct SnapshotStorage {
    expanded_devices: DeviceMap,
}

const MAX_CHUNK_METADATA: u64 = 16 * 1024;

impl Local {
    /// Copies an existing snapshot to a stopped instance with no profiles, in a different pool.
    ///
    /// Incus transfers storage between pools, which keeps the new root disk independent of the
    /// source snapshot. The source and destination projects can differ.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid target, a missing snapshot or root pool, dependent disks,
    /// a same-pool request, or an Incus operation that fails or exceeds the deadline.
    pub fn copy_snapshot_without_profiles(
        &self,
        source: &SnapshotSource,
        target: &BackupTarget<'_>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let BackupTarget {
            project,
            name,
            pool,
        } = *target;
        names(project, name)?;
        names(&source.project, &source.instance)?;
        resources(&[&source.project, project, &source.snapshot, pool])?;
        let path = snapshot::named_path(
            &encoded(&source.project),
            &source.instance,
            &source.snapshot,
        );
        let saved: SnapshotStorage = self
            .query_optional(&path, deadline)?
            .ok_or_else(|| Failure::new("incus.source_missing", path))?;
        let (key, mut disk) = root_disk(saved.expanded_devices)?;
        let source_pool = disk
            .get_mut("pool")
            .filter(|pool| !pool.is_empty())
            .ok_or_else(|| {
                Failure::new(
                    "incus.source_invalid",
                    "the snapshot root disk has no storage pool",
                )
            })?;
        if source_pool == pool {
            return Err(Failure::new(
                "incus.input_invalid",
                "snapshot copy requires a different storage pool",
            ));
        }
        pool.clone_into(source_pool);

        let url = format!("/1.0/instances?project={}", encoded(project));
        self.change(
            "POST",
            &url,
            Some(&json!({
                "name": name,
                "profiles": [],
                "devices": BTreeMap::from([(key, disk)]),
                "source": {
                    "type": "copy",
                    "source": format!("{}/{}", source.instance, source.snapshot),
                    "project": source.project,
                    "instance_only": true,
                },
            })),
            None,
            deadline,
        )
    }

    /// Lists the names of an instance's snapshots in one read. A missing instance yields an empty list.
    ///
    /// # Errors
    /// Returns an error for invalid names, a malformed list, or an Incus error other than HTTP 404.
    pub fn list_snapshots(
        &self,
        project: &str,
        instance: &str,
        deadline: Instant,
    ) -> Result<Vec<String>, Failure> {
        names(project, instance)?;
        resources(&[project])?;
        let path = format!(
            "/1.0/instances/{instance}/snapshots?project={}",
            encoded(project)
        );
        let answer = self.server.until(deadline).request("GET", &path, None)?;
        match answer {
            Answer::Error(404, _) => Ok(Vec::new()),
            answer => read::snapshot_names(
                answer,
                &path,
                &format!("/1.0/instances/{instance}/snapshots/"),
                project,
            ),
        }
    }

    /// Streams a portable zstd backup of an instance into the writer, excluding snapshots.
    ///
    /// # Errors
    /// Returns an error for invalid names, a failed or incomplete backup stream, a failed writer,
    /// or an expired deadline. An error may leave partial data in the writer.
    pub fn export_instance_zstd(
        &self,
        project: &str,
        instance: &str,
        writer: &mut impl Write,
        deadline: Instant,
    ) -> Result<(), Failure> {
        self.export_instance(project, instance, writer, deadline, "zstd")
    }

    /// Streams an uncompressed, portable backup, excluding snapshots.
    ///
    /// # Errors
    /// Returns an error for an invalid target, an incomplete backup stream, a failed writer, or an expired deadline.
    pub fn export_instance_tar(
        &self,
        project: &str,
        instance: &str,
        writer: &mut impl Write,
        deadline: Instant,
    ) -> Result<(), Failure> {
        self.export_instance(project, instance, writer, deadline, "none")
    }

    /// Streams a portable zstd backup of custom volume `volume` on `pool` into the writer, excluding snapshots.
    ///
    /// # Errors
    /// Returns an error for invalid names, a failed or incomplete backup stream, a failed writer,
    /// or an expired deadline. An error may leave partial data in the writer.
    pub fn export_volume_zstd(
        &self,
        project: &str,
        pool: &str,
        volume: &str,
        writer: &mut impl Write,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[project, pool, volume])?;
        let url = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}/backups?project={}",
            encoded(pool),
            encoded(volume),
            encoded(project)
        );
        let body = json!({
            "volume_only": true,
            "optimized_storage": false,
            "compression_algorithm": "zstd",
        });
        self.export_direct(&url, &body, writer, deadline)
    }

    fn export_instance(
        &self,
        project: &str,
        instance: &str,
        writer: &mut impl Write,
        deadline: Instant,
        compression: &str,
    ) -> Result<(), Failure> {
        names(project, instance)?;
        let url = format!(
            "/1.0/instances/{instance}/backups?project={}",
            encoded(project)
        );
        let body = json!({
            "instance_only": true,
            "optimized_storage": false,
            "compression_algorithm": compression,
        });
        self.export_direct(&url, &body, writer, deadline)
    }

    /// Streams the backup Incus answers to `POST url` with `body` directly, without keeping it on the server.
    fn export_direct(
        &self,
        url: &str,
        body: &serde_json::Value,
        writer: &mut impl Write,
        deadline: Instant,
    ) -> Result<(), Failure> {
        let body = body.to_string();
        transfer("POST", url, || {
            let mut socket = self.server.until(deadline).timed_stream()?;
            // Incus aborts a failed direct backup mid-stream. HTTP/1.1 lets us detect a missing
            // final chunk even if the server has already sent 200 and part of the archive.
            write!(socket, "POST {url} HTTP/1.1\r\nHost: incus\r\nConnection: close\r\nAccept: application/octet-stream\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len())?;
            let mut response = read_response(socket)?;
            if response.status != 200 {
                return Err(io::Error::other(format!("HTTP {}", response.status)));
            }
            match (
                response.header("Transfer-Encoding"),
                response.header("Content-Length"),
            ) {
                (Some(encoding), None) if encoding.eq_ignore_ascii_case("chunked") => {
                    copy_chunks(&mut response.body, writer)
                }
                (None, Some(length)) => {
                    let length = length.parse().map_err(io::Error::other)?;
                    copy_exact(&mut response.body, writer, length)
                }
                _ => Err(io::Error::other(
                    "backup response has no supported HTTP framing",
                )),
            }
        })
    }
}

fn copy_exact(reader: &mut impl Read, writer: &mut impl Write, length: u64) -> io::Result<()> {
    if io::copy(&mut reader.take(length), writer)? != length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

fn copy_chunks(reader: &mut impl BufRead, writer: &mut impl Write) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        let header = chunk_line(&mut (&mut *reader).take(MAX_CHUNK_METADATA), &mut line)?;
        let size = header.split_once(';').map_or(header, |(size, _)| size);
        let length = u64::from_str_radix(size, 16).map_err(io::Error::other)?;
        if length == 0 {
            let mut trailers = reader.take(MAX_CHUNK_METADATA);
            while !chunk_line(&mut trailers, &mut line)?.is_empty() {}
            return Ok(());
        }
        copy_exact(reader, writer, length)?;
        let mut end = [0; 2];
        reader.read_exact(&mut end)?;
        if end != *b"\r\n" {
            return Err(io::Error::other("invalid HTTP chunk terminator"));
        }
    }
}

fn chunk_line<'a>(reader: &mut impl BufRead, line: &'a mut Vec<u8>) -> io::Result<&'a str> {
    line.clear();
    reader.read_until(b'\n', line)?;
    let data = line
        .strip_suffix(b"\r\n")
        .ok_or(io::ErrorKind::UnexpectedEof)?;
    std::str::from_utf8(data).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    const SOURCE_FILES: &[&str] = &[
        "/var/lib/orbit/workspace-checkout",
        "/etc/orbit/php/conf.d/99-orbit-runtime.ini",
    ];
    const INSTANCE: &str = "/1.0/instances/instance-19?project=orbit";

    #[test]
    fn a_seed_keeps_its_root_and_disk_idmap_but_replaces_its_start_settings_once() {
        let fake = crate::fake::Fake::new();
        let initial = json!({
            "name": "instance-19", "type": "container", "status": "Stopped",
            "profiles": ["old"], "ephemeral": true,
            "config": {
                "boot.autostart": "true", "raw.lxc": "stale", "volatile.last_state.idmap": "old disk map",
                "volatile.idmap.base": "destination base", "volatile.idmap.next": "destination map",
                "volatile.idmap.current": "current map"
            },
            "devices": {"root": {"type": "disk", "path": "/", "pool": "local"}}
        });
        fake.insert(INSTANCE, initial.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let incus = NodeSystem::new(fake.socket(), deadline);
        let settings = BTreeMap::from([("security.idmap.isolated".into(), "true".into())]);
        incus
            .prepare_seed(
                "orbit",
                "instance-19",
                "abc",
                settings.clone(),
                SOURCE_FILES,
            )
            .unwrap();
        incus
            .prepare_seed(
                "orbit",
                "instance-19",
                "abc",
                settings.clone(),
                SOURCE_FILES,
            )
            .unwrap();
        let wrong = incus
            .prepare_seed("orbit", "instance-19", "xyz", settings, SOURCE_FILES)
            .unwrap_err();
        assert_eq!(wrong.code, "instance.seed_archive_mismatch");

        let calls = fake.calls();
        let deletions = calls
            .iter()
            .filter(|call| call.method == "DELETE")
            .map(|call| call.target.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            deletions,
            [
                "/1.0/instances/instance-19/files?project=orbit&path=%2Fvar%2Flib%2Forbit%2Fworkspace-checkout",
                "/1.0/instances/instance-19/files?project=orbit&path=%2Fetc%2Forbit%2Fphp%2Fconf.d%2F99-orbit-runtime.ini",
            ]
        );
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
                "volatile.last_state.idmap": "old disk map",
                "volatile.idmap.base": "destination base",
                "volatile.idmap.current": "current map",
                "volatile.idmap.next": "destination map"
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
            .prepare_seed("orbit", "instance-19", "abc", BTreeMap::new(), SOURCE_FILES)
            .unwrap_err();
        assert_eq!(error.code, "instance.seed_archive_shape");
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(fake.calls()[0].method, "GET");
    }
}
