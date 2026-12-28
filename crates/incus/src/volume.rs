//! Custom filesystem volumes: empty volume convergence, snapshots, local copy-on-write copies,
//! and peer-to-peer HTTPS push-refresh migration.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{ErrorKind, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, ClientConnection, StreamOwned};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::api::{parse, status, Answer, API_FAILED, MAX_ANSWER, TIMEOUT};
use crate::exec::encoded;
use crate::project::allow_migration_server;
use crate::read::encode;
use crate::NodeSystem as Client;
use crate::{connect, not_converged, plain, resource, resources, Failure, Local, State, NAME};

const SOURCE_KEY: &str = "user.source";
const COPYING_KEY: &str = "user.source.copying";

/// Code returned when a peer Incus HTTPS server's certificate does not match the pinned
/// certificate or SHA-256 fingerprint.
pub const TLS_PIN_MISMATCH: &str = "incus.tls_pin_mismatch";

/// Whether a local custom volume copy includes the source volume's snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum VolumeCopyScope {
    /// Copy the volume together with its snapshots (`volume_only: false`).
    WithSnapshots,
    /// Copy only the volume (or snapshot) contents without child snapshots (`volume_only: true`).
    VolumeOnly,
}

/// mTLS client identity and pinned server certificate for a remote peer Incus HTTPS endpoint
/// (such as `https://10.44.0.12:8444`).
#[derive(Clone, PartialEq, Eq)]
pub struct PeerTls<'a> {
    /// Target Incus HTTPS base URL, without path or query (for example `https://10.44.0.12:8444`).
    pub base_url: &'a str,
    /// PEM-encoded client certificate trusted by the target Incus server.
    pub client_cert_pem: &'a str,
    /// PEM-encoded private key matching `client_cert_pem`.
    pub client_key_pem: &'a str,
    /// PEM-encoded server certificate of the target Incus daemon. Used both to pin HTTPS requests
    /// and forwarded in `target.certificate` so the local source daemon pins the `wss://` streams.
    pub server_cert_pem: &'a str,
    /// Optional expected SHA-256 hex fingerprint (64 hex chars, colons allowed) of
    /// `server_cert_pem`. Checked before any network dial.
    pub server_cert_sha256: Option<&'a str>,
}

impl fmt::Debug for PeerTls<'_> {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.debug_struct("PeerTls")
            .field("base_url", &self.base_url)
            .field("client_cert_pem_len", &self.client_cert_pem.len())
            .field("client_key_pem", &"<redacted>")
            .field("server_cert_pem_len", &self.server_cert_pem.len())
            .field("server_cert_sha256", &self.server_cert_sha256)
            .finish()
    }
}

/// Request for [`Local::volume_push_refresh`]: pushes a local custom filesystem volume and its
/// snapshots to a peer Incus server using native push migration (`mode: "push"`, `refresh: true`,
/// `volume_only: false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VolumePushRefresh<'a> {
    /// Incus project holding the source volume on the local daemon.
    pub source_project: &'a str,
    /// Storage pool holding the source volume on the local daemon.
    pub source_pool: &'a str,
    /// Custom volume name on the local daemon.
    pub source_volume: &'a str,
    /// Incus project receiving the volume on the target daemon.
    pub target_project: &'a str,
    /// Storage pool receiving the volume on the target daemon.
    pub target_pool: &'a str,
    /// Custom volume name on the target daemon.
    pub target_volume: &'a str,
    /// Target Incus HTTPS endpoint and mTLS/pinned-certificate credentials.
    pub target: &'a PeerTls<'a>,
}

/// Volume request parameters for the Incus client.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Custom daemon socket path.
    #[serde(default)]
    pub socket: Option<String>,
    /// Incus project name.
    pub project: String,
    /// Incus storage pool name.
    pub pool: String,
    /// Incus resource name.
    pub name: String,
    /// Desired presence or running state.
    pub state: State,
    /// Deadline budget in milliseconds.
    pub timeout_ms: u64,
    /// Configuration keys and their values.
    #[serde(default)]
    pub config: BTreeMap<String, String>,
    /// With `absent`: delete the volume with its snapshots and backups, as Incus's `DELETE` does.
    #[serde(default)]
    pub with_snapshots: bool,
}

/// Ensures an empty filesystem volume or removes an unused custom volume in its own project.
///
/// # Errors
///
/// Returns an error when the project does not own its storage, the resource conflicts, Incus refuses
/// the request, or the deadline expires.
pub fn volume_ensure(input: &Input) -> Result<u32, Failure> {
    if input.config.contains_key(SOURCE_KEY)
        || input.config.contains_key(COPYING_KEY)
        || input.config.keys().any(|key| key.starts_with("volatile."))
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "config may not set user.source or a volatile key",
        ));
    }
    let path = format!(
        "/1.0/storage-pools/{}/volumes/custom/{}?project={}",
        input.pool, input.name, input.project
    );
    match input.state {
        State::Absent if input.config.is_empty() => absent(input, &path),
        State::Present if !input.with_snapshots => empty(input, &path),
        _ => Err(Failure::new(
            "incus.input_invalid",
            "present takes config and absent takes with_snapshots",
        )),
    }
}

fn absent(input: &Input, path: &str) -> Result<u32, Failure> {
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.pool, &input.name],
    )?;
    owns_storage(&client, &input.project)?;
    let Some((volume, _)) = client.get(path)? else {
        return Ok(0);
    };
    refuse_unsupported(&volume, &input.name)?;
    if volume["config"].get(COPYING_KEY).is_some() && !client.copies(&input.project)?.is_empty() {
        return Err(Failure::new(
            "incus.copy_in_progress",
            format!("{} may still be being copied", input.name),
        ));
    }
    if volume["used_by"]
        .as_array()
        .is_none_or(|used| !used.is_empty())
    {
        return Err(Failure::new(
            "incus.volume_in_use",
            format!("{} is used by {}", input.name, volume["used_by"]),
        ));
    }
    // A DELETE also removes the volume's snapshots and backups, which are resources of their own: only `with_snapshots`
    // orders them gone with it.
    if !input.with_snapshots {
        for (kind, code) in [
            ("snapshots", "incus.volume_has_snapshots"),
            ("backups", "incus.volume_has_backups"),
        ] {
            let list = format!(
                "/1.0/storage-pools/{}/volumes/custom/{}/{kind}?project={}",
                input.pool, input.name, input.project
            );
            let (names, _) = client
                .get(&list)?
                .ok_or_else(|| not_converged(&input.name))?;
            if names.as_array().is_none_or(|names| !names.is_empty()) {
                return Err(Failure::new(
                    code,
                    format!("{} has {kind} {names}", input.name),
                ));
            }
        }
    }
    // The one DELETE follows the fresh read: Incus deletes no snapshot of a volume it refuses, and an attached volume refuses
    // above, so `with_snapshots` removes only what that read found free.
    client.change("DELETE", path, None, None)?;
    match client.get(path)? {
        None => Ok(1),
        Some(_) => Err(not_converged(&input.name)),
    }
}

/// Refuses a project whose custom volumes Incus keeps in `default` (`features.storage.volumes` off), so every read and write
/// acts in the project the order names and never silently in another. The name is percent-encoded once, so a caller that
/// admits a `#` or a `:` still addresses that project.
pub(crate) fn owns_storage(client: &Client, project: &str) -> Result<(), Failure> {
    let (found, _) = client
        .get(&format!("/1.0/projects/{}", encode(project)))?
        .ok_or_else(|| Failure::new("incus.project_missing", project.to_owned()))?;
    if found["config"]["features.storage.volumes"] == "true" {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.project_storage_not_owned",
            format!("{project} keeps its volumes in default"),
        ))
    }
}

/// An empty filesystem volume with `config`. A volume of that name that records a source is a copy and refuses; an empty
/// one only converges its keys. Answers the number of changes, 0 on a repeat.
fn empty(input: &Input, path: &str) -> Result<u32, Failure> {
    let client = connect(
        input.socket.as_deref(),
        input.timeout_ms,
        &[&input.project, &input.pool, &input.name],
    )?;
    if input
        .config
        .iter()
        .any(|(key, value)| !NAME.is_match(key) || !plain(value))
    {
        return Err(Failure::new(
            "incus.input_invalid",
            "a config key is not a plain key, or a value is empty or padded",
        ));
    }
    owns_storage(&client, &input.project)?;
    let mut changes = 0;
    let (found, etag) = if let Some(found) = client.get(path)? {
        found
    } else {
        let list = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            input.pool, input.project
        );
        let body = json!({"name": input.name, "type": "custom", "content_type": "filesystem", "config": input.config});
        client.change("POST", &list, Some(&body), None)?;
        changes += 1;
        client
            .get(path)?
            .ok_or_else(|| not_converged(&input.name))?
    };
    refuse_unsupported(&found, &input.name)?;
    if found["config"].get(SOURCE_KEY).is_some() || found["content_type"] != "filesystem" {
        return Err(Failure::new(
            "incus.volume_source_conflict",
            format!("{} is not an empty filesystem volume", input.name),
        ));
    }
    if input
        .config
        .iter()
        .all(|(key, value)| config_matches(key, &found["config"][key.as_str()], value))
    {
        return Ok(changes);
    }
    put(&client, path, &found, etag.as_deref(), &input.config)?;
    let (volume, _) = client
        .get(path)?
        .ok_or_else(|| not_converged(&input.name))?;
    if input
        .config
        .iter()
        .all(|(key, value)| config_matches(key, &volume["config"][key.as_str()], value))
    {
        Ok(changes + 1)
    } else {
        Err(not_converged(&input.name))
    }
}

/// Compares a volume config entry against `wanted`. For `size`, accepts normalized byte-size
/// representations (such as `20GiB`, `20480MiB`, `21474836480`, `21474836480B`) that denote the
/// exact same byte count so `volume_ensure` stays idempotent across Incus unit normalization.
fn config_matches(key: &str, actual: &Value, wanted: &str) -> bool {
    let Some(actual) = actual.as_str() else {
        return false;
    };
    if actual == wanted {
        return true;
    }
    if key == "size" {
        if let (Some(a), Some(w)) = (parse_size_bytes(actual), parse_size_bytes(wanted)) {
            return a == w;
        }
    }
    false
}

/// Converts a whole Incus size with an optional binary or SI unit to bytes.
#[must_use]
pub fn parse_size_bytes(value: &str) -> Option<u64> {
    const UNITS: [(&str, u64); 13] = [
        ("KiB", 1024),
        ("MiB", 1024_u64.pow(2)),
        ("GiB", 1024_u64.pow(3)),
        ("TiB", 1024_u64.pow(4)),
        ("PiB", 1024_u64.pow(5)),
        ("kB", 1000),
        ("KB", 1000),
        ("MB", 1000_u64.pow(2)),
        ("GB", 1000_u64.pow(3)),
        ("TB", 1000_u64.pow(4)),
        ("PB", 1000_u64.pow(5)),
        ("B", 1),
        ("", 1),
    ];
    let trimmed = value.trim();
    for (suffix, multiplier) in UNITS {
        let Some(digits) = trimmed.strip_suffix(suffix) else {
            continue;
        };
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return digits.parse::<u64>().ok()?.checked_mul(multiplier);
        }
    }
    None
}

fn put(
    client: &Client,
    path: &str,
    found: &Value,
    etag: Option<&str>,
    keys: &BTreeMap<String, String>,
) -> Result<(), Failure> {
    let mut config = found["config"].as_object().cloned().unwrap_or_default();
    config.remove(COPYING_KEY);
    for (key, value) in keys {
        config.insert(key.clone(), json!(value));
    }
    let body =
        json!({"config": config, "description": found["description"].as_str().unwrap_or("")});
    client.change("PUT", path, Some(&body), etag)
}

/// Refuses a volume this primitive does not handle: an ISO volume, which Incus imports rather than copies.
fn refuse_unsupported(volume: &Value, name: &str) -> Result<(), Failure> {
    if volume["content_type"] == "iso" {
        return Err(Failure::new(
            "incus.volume_type_unsupported",
            format!("{name} is an ISO volume"),
        ));
    }
    Ok(())
}

impl Local {
    /// Lists custom volume names in `pool` and `project` (excluding snapshot URLs that Incus
    /// includes alongside custom volumes in the collection response). Returns an empty list if the
    /// storage pool or project has no custom volumes (or returns HTTP 404).
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid resource names, `incus.api_failed` if Incus
    /// refuses the request or returns unexpected volume URLs, or `incus.operation_timeout` past
    /// `deadline`.
    pub fn volume_names(
        &self,
        project: &str,
        pool: &str,
        deadline: Instant,
    ) -> Result<Vec<String>, Failure> {
        resources(&[project, pool])?;
        let pool_enc = encoded(pool);
        let path = format!(
            "/1.0/storage-pools/{pool_enc}/volumes/custom?project={}",
            encoded(project),
        );
        let Some(urls) = self.query_optional::<Vec<String>>(&path, deadline)? else {
            return Ok(Vec::new());
        };
        let encoded_prefix = format!("/1.0/storage-pools/{pool_enc}/volumes/custom/");
        let raw_prefix = format!("/1.0/storage-pools/{pool}/volumes/custom/");
        let mut names = Vec::with_capacity(urls.len());
        for entry in &urls {
            let entry_path = entry.split_once('?').map_or(entry.as_str(), |(p, _)| p);
            let rest = entry_path
                .strip_prefix(&encoded_prefix)
                .or_else(|| entry_path.strip_prefix(&raw_prefix))
                .filter(|seg| !seg.is_empty())
                .ok_or_else(|| {
                    Failure::new(
                        API_FAILED,
                        format!("GET {path}: unexpected custom volume URL {entry:?}"),
                    )
                })?;
            // Incus lists custom volume snapshots alongside custom volumes under
            // `/volumes/custom/<name>/snapshots/<snap>`. Skip snapshot URLs here.
            if rest.contains("/snapshots/") {
                continue;
            }
            if rest.contains('/') {
                return Err(Failure::new(
                    API_FAILED,
                    format!("GET {path}: unexpected custom volume URL {entry:?}"),
                ));
            }
            let decoded = percent_decode(rest).ok_or_else(|| {
                Failure::new(
                    API_FAILED,
                    format!("GET {path}: invalid percent-encoding in custom volume URL {entry:?}"),
                )
            })?;
            names.push(decoded);
        }
        Ok(names)
    }

    /// Creates a snapshot named `snapshot` of custom volume `volume` in `pool` and `project`, and
    /// waits for Incus to finish.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid resource names, `incus.api_failed` if Incus
    /// refuses or fails the snapshot operation, or `incus.operation_timeout` past `deadline`.
    pub fn volume_snapshot_create(
        &self,
        project: &str,
        pool: &str,
        volume: &str,
        snapshot: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[project, pool, volume, snapshot])?;
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}/snapshots?project={}",
            encoded(pool),
            encoded(volume),
            encoded(project),
        );
        let body = json!({ "name": snapshot });
        self.server
            .until(deadline)
            .change("POST", &path, Some(&body), None)
    }

    /// Restores the custom volume to its named snapshot without mounting it.
    ///
    /// # Errors
    /// Returns an error for invalid names or if Incus refuses or cannot finish the restore.
    pub fn volume_restore(
        &self,
        project: &str,
        pool: &str,
        volume: &str,
        snapshot: &str,
        tag: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[project, pool, volume, snapshot])?;
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}?project={}",
            encoded(pool),
            encoded(volume),
            encoded(project)
        );
        self.server.until(deadline).change(
            "PUT",
            &path,
            Some(&json!({"restore":snapshot})),
            Some(tag),
        )
    }

    /// Lists snapshot names of custom volume `volume` in `pool` and `project`.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid resource names, `incus.api_failed` if Incus
    /// refuses the request or returns unexpected snapshot URLs, or `incus.operation_timeout` past
    /// `deadline`.
    pub fn volume_snapshot_list(
        &self,
        project: &str,
        pool: &str,
        volume: &str,
        deadline: Instant,
    ) -> Result<Vec<String>, Failure> {
        resources(&[project, pool, volume])?;
        let pool_enc = encoded(pool);
        let volume_enc = encoded(volume);
        let path = format!(
            "/1.0/storage-pools/{pool_enc}/volumes/custom/{volume_enc}/snapshots?project={}",
            encoded(project),
        );
        let urls: Vec<String> = self.query(&path, deadline)?;
        let encoded_prefix =
            format!("/1.0/storage-pools/{pool_enc}/volumes/custom/{volume_enc}/snapshots/");
        let raw_prefix = format!("/1.0/storage-pools/{pool}/volumes/custom/{volume}/snapshots/");
        let mut names = Vec::with_capacity(urls.len());
        for entry in &urls {
            let entry_path = entry.split_once('?').map_or(entry.as_str(), |(p, _)| p);
            let segment = entry_path
                .strip_prefix(&encoded_prefix)
                .or_else(|| entry_path.strip_prefix(&raw_prefix))
                .filter(|seg| !seg.is_empty() && !seg.contains('/'))
                .ok_or_else(|| {
                    Failure::new(
                        API_FAILED,
                        format!("GET {path}: unexpected snapshot URL {entry:?}"),
                    )
                })?;
            let decoded = percent_decode(segment).ok_or_else(|| {
                Failure::new(
                    API_FAILED,
                    format!("GET {path}: invalid percent-encoding in snapshot URL {entry:?}"),
                )
            })?;
            names.push(decoded);
        }
        Ok(names)
    }

    /// Deletes snapshot `snapshot` of custom volume `volume` in `pool` and `project`, and waits
    /// for Incus to finish. Absence (HTTP 404) is treated as success.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid resource names, `incus.api_failed` if Incus
    /// refuses or fails the deletion, or `incus.operation_timeout` past `deadline`.
    pub fn volume_snapshot_delete(
        &self,
        project: &str,
        pool: &str,
        volume: &str,
        snapshot: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[project, pool, volume, snapshot])?;
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}/snapshots/{}?project={}",
            encoded(pool),
            encoded(volume),
            encoded(snapshot),
            encoded(project),
        );
        let server = self.server.until(deadline);
        match server.request("DELETE", &path, None)? {
            Answer::Sync(_) | Answer::Error(404, _) => Ok(()),
            Answer::Async(operation) => server.wait(&operation),
            Answer::Error(code, error) => Err(Failure::new(
                API_FAILED,
                format!("DELETE {path}: {code} {error}"),
            )),
        }
    }

    /// Renames snapshot `from` of custom volume `volume` in `pool` and `project` to `to`, and waits for Incus to finish.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid resource names, `incus.api_failed` if Incus
    /// refuses or fails the rename, or `incus.operation_timeout` past `deadline`.
    pub fn volume_snapshot_rename(
        &self,
        project: &str,
        pool: &str,
        volume: &str,
        from: &str,
        to: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[project, pool, volume, from, to])?;
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}/snapshots/{}?project={}",
            encoded(pool),
            encoded(volume),
            encoded(from),
            encoded(project),
        );
        self.server
            .until(deadline)
            .change("POST", &path, Some(&json!({ "name": to })), None)
    }

    /// Copies a local custom filesystem volume or volume snapshot (`<volume>` or
    /// `<volume>/<snapshot>`) into a new custom volume `target` inside `pool` and `project`, and
    /// waits for Incus to finish.
    ///
    /// Uses Incus's `StorageVolumesPost` (`source.type = "copy"`, `source.pool`, `source.name`,
    /// `source.volume_only`) so Btrfs/ZFS pools perform an instant local copy-on-write clone.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid resource names or source format,
    /// `incus.api_failed` if Incus refuses or fails the copy, or `incus.operation_timeout` past
    /// `deadline`.
    pub fn volume_copy_local(
        &self,
        project: &str,
        pool: &str,
        source: &str,
        target: &str,
        scope: VolumeCopyScope,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[project, pool, target])?;
        validate_copy_source(source)?;
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            encoded(pool),
            encoded(project),
        );
        let volume_only = matches!(scope, VolumeCopyScope::VolumeOnly);
        let body = json!({
            "name": target,
            "type": "custom",
            "content_type": "filesystem",
            "source": {
                "type": "copy",
                "pool": pool,
                "name": source,
                "volume_only": volume_only,
            },
        });
        self.server
            .until(deadline)
            .change("POST", &path, Some(&body), None)
    }

    /// Copies a custom volume snapshot `<volume>/<snapshot>` of `source_pool` in `source_project` into a new custom
    /// volume `target` of `target_pool` in `target_project`, without the source's other snapshots, and waits for Incus to
    /// finish. Incus clones within one pool and streams between pools.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid resource names or a source that is not `<volume>/<snapshot>`,
    /// `incus.api_failed` if Incus refuses or fails the copy, or `incus.operation_timeout` past `deadline`.
    #[expect(
        clippy::too_many_arguments,
        reason = "both ends of the copy are named in full"
    )]
    pub fn volume_copy_from(
        &self,
        source_project: &str,
        source_pool: &str,
        source: &str,
        target_project: &str,
        target_pool: &str,
        target: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[
            source_project,
            source_pool,
            target_project,
            target_pool,
            target,
        ])?;
        validate_copy_source(source)?;
        if !source.contains('/') {
            return Err(Failure::new(
                "incus.input_invalid",
                "the source must be <volume>/<snapshot>",
            ));
        }
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            encoded(target_pool),
            encoded(target_project),
        );
        let body = json!({
            "name": target,
            "type": "custom",
            "content_type": "filesystem",
            "source": {
                "type": "copy",
                "project": source_project,
                "pool": source_pool,
                "name": source,
                "volume_only": true,
            },
        });
        self.server
            .until(deadline)
            .change("POST", &path, Some(&body), None)
    }

    /// Pushes a local custom filesystem volume together with its snapshots to a remote peer Incus
    /// HTTPS server using Incus's native two-step push migration (`mode: "push"`, `refresh: true`,
    /// `volume_only: false`).
    ///
    /// - Step 0 (local Unix socket): lists the target server in the source project's
    ///   `restricted.migrations.servers`, without which Incus 7.8 refuses the push.
    /// - Step 1 (`POST` to target HTTPS): creates/refreshes the receiving migration operation and
    ///   collects its websocket secrets (`control`, `fs`).
    /// - Step 2 (`POST` to local Unix socket): instructs the local source daemon to push to the
    ///   target operation URL, pinning `target.certificate` for its `wss://` streams.
    /// - Step 3: waits concurrently for both source and target operations to finish cleanly.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for invalid names, URL, or PEM inputs; `incus.tls_pin_mismatch`
    /// if the peer server certificate does not match the pinned certificate or SHA-256 fingerprint;
    /// `incus.api_failed` if either daemon refuses or fails the migration; or
    /// `incus.operation_timeout` past `deadline`.
    pub fn volume_push_refresh(
        &self,
        request: &VolumePushRefresh<'_>,
        deadline: Instant,
    ) -> Result<(), Failure> {
        resources(&[
            request.source_project,
            request.source_pool,
            request.source_volume,
            request.target_project,
            request.target_pool,
            request.target_volume,
        ])?;
        let remote = RemotePeer::new(request.target, deadline)?;
        let source_server = self.server.until(deadline);

        // Step 0: let the restricted source project connect to exactly the server that step 2 names. Before step 1, so a
        // refusal leaves no receiving operation behind.
        allow_migration_server(
            &source_server,
            request.source_project,
            &remote.target.authority,
        )?;

        // Step 1: open receiving migration sink on the target HTTPS daemon.
        let target_path = format!(
            "/1.0/storage-pools/{}/volumes/custom?project={}",
            encoded(request.target_pool),
            encoded(request.target_project),
        );
        let target_body = json!({
            "name": request.target_volume,
            "type": "custom",
            "content_type": "filesystem",
            "source": {
                "type": "migration",
                "mode": "push",
                "refresh": true,
                "volume_only": false,
            },
        });
        let (code, envelope) = remote.envelope("POST", &target_path, Some(&target_body))?;
        let (target_operation, secrets) = parse_push_sink_operation(&target_path, code, &envelope)?;

        // Step 2: start push migration on the local source daemon.
        // Incus 7.0.2 constructs `wss://<target.operation>/websocket`, so `target.operation` must
        // NOT carry any `?project=...` query string.
        let source_path = format!(
            "/1.0/storage-pools/{}/volumes/custom/{}?project={}",
            encoded(request.source_pool),
            encoded(request.source_volume),
            encoded(request.source_project),
        );
        let target_operation_url = format!("{}{target_operation}", remote.base_url());
        let source_body = json!({
            "name": request.source_volume,
            "pool": request.source_pool,
            "migration": true,
            "volume_only": false,
            "target": {
                "operation": target_operation_url,
                "certificate": request.target.server_cert_pem,
                "secrets": secrets,
            },
        });
        let source_operation = match source_server.request("POST", &source_path, Some(&source_body))
        {
            Ok(Answer::Async(op)) => Some(op),
            Ok(Answer::Sync(_)) => None,
            Ok(Answer::Error(status_code, error)) => {
                remote.cancel_best_effort(&target_operation);
                return Err(Failure::new(
                    API_FAILED,
                    scrub_secrets(
                        &format!("POST {source_path}: {status_code} {error}"),
                        &secrets,
                    ),
                ));
            }
            Err(error) => {
                remote.cancel_best_effort(&target_operation);
                return Err(scrub_failure(&error, &secrets));
            }
        };

        // Step 3: wait for both source and target operations concurrently within the shared deadline.
        let (source_result, target_result) = std::thread::scope(|scope| {
            let target_handle = scope.spawn(|| remote.wait(&target_operation));
            let source_result = match source_operation.as_deref() {
                Some(op) => source_server.wait(op),
                None => Ok(()),
            };
            let target_result = target_handle.join().unwrap_or_else(|_| {
                Err(Failure::new(
                    API_FAILED,
                    "target migration wait thread ended unexpectedly",
                ))
            });
            (source_result, target_result)
        });

        match (source_result, target_result) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(src), Ok(())) => Err(scrub_failure(
                &Failure::new(src.code, format!("source migration failed: {}", src.detail)),
                &secrets,
            )),
            (Ok(()), Err(dst)) => Err(scrub_failure(
                &Failure::new(dst.code, format!("target migration failed: {}", dst.detail)),
                &secrets,
            )),
            (Err(src), Err(dst)) => {
                let code = if src.code == TIMEOUT && dst.code != TIMEOUT {
                    dst.code
                } else {
                    src.code
                };
                Err(scrub_failure(
                    &Failure::new(
                        code,
                        format!(
                            "source migration failed: {}; target migration failed: {}",
                            src.detail, dst.detail
                        ),
                    ),
                    &secrets,
                ))
            }
        }
    }
}

fn validate_copy_source(source: &str) -> Result<(), Failure> {
    let valid = match source.split_once('/') {
        Some((vol, snap)) => resource(vol) && resource(snap),
        None => resource(source),
    };
    if valid {
        Ok(())
    } else {
        Err(Failure::new(
            "incus.input_invalid",
            format!("{source:?} is not a custom volume or volume/snapshot reference"),
        ))
    }
}

pub(super) fn parse_push_sink_operation(
    path: &str,
    code: u16,
    envelope: &Value,
) -> Result<(String, BTreeMap<String, String>), Failure> {
    let operation = envelope["operation"]
        .as_str()
        .filter(|_| (200..300).contains(&code) && envelope["type"] == "async")
        .ok_or_else(|| {
            Failure::new(
                API_FAILED,
                format!(
                    "POST {path}: HTTP {code} {}",
                    envelope["error"].as_str().unwrap_or("not an async answer")
                ),
            )
        })?
        .to_owned();
    let id = operation
        .strip_prefix("/1.0/operations/")
        .unwrap_or_default();
    if id.is_empty()
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(Failure::new(
            API_FAILED,
            format!("{operation}: an operation id outside its shape"),
        ));
    }
    let metadata = envelope
        .pointer("/metadata/metadata")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Failure::new(
                API_FAILED,
                format!("{operation}: missing migration websocket secrets"),
            )
        })?;
    let mut secrets = BTreeMap::new();
    for (key, value) in metadata {
        if let Some(secret) = value.as_str() {
            if secret.is_empty()
                || secret
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err(Failure::new(
                    API_FAILED,
                    format!("{operation}: invalid migration secret for {key:?}"),
                ));
            }
            secrets.insert(key.clone(), secret.to_owned());
        }
    }
    for required in ["control", "fs"] {
        if !secrets.contains_key(required) {
            return Err(Failure::new(
                API_FAILED,
                format!("{operation}: missing required {required:?} migration secret"),
            ));
        }
    }
    Ok((operation, secrets))
}

fn scrub_secrets(text: &str, secrets: &BTreeMap<String, String>) -> String {
    let mut cleaned = text.to_owned();
    for secret in secrets.values() {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret.as_str(), "<secret>");
        }
    }
    cleaned
}

fn scrub_failure(failure: &Failure, secrets: &BTreeMap<String, String>) -> Failure {
    Failure {
        code: failure.code,
        detail: scrub_secrets(&failure.detail, secrets),
    }
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        if byte == b'%' {
            let hex = bytes
                .get(index + 1..index + 3)
                .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))?;
            let hex = std::str::from_utf8(hex).ok()?;
            decoded.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            decoded.push(byte);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

struct ParsedTargetUrl {
    base_url: String,
    authority: String,
    host: String,
    port: u16,
    server_name: ServerName<'static>,
}

fn parse_target_url(raw: &str) -> Result<ParsedTargetUrl, Failure> {
    let invalid = |detail: &str| Failure::new("incus.input_invalid", detail);
    let rest = raw
        .strip_prefix("https://")
        .ok_or_else(|| invalid("target base_url must use https://"))?;
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| matches!(c, '/' | '?' | '#' | '@') || c.is_whitespace() || c.is_control())
    {
        return Err(invalid(
            "target base_url must be https://host[:port] with no path, query, or userinfo",
        ));
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (addr, tail) = bracketed
            .split_once(']')
            .ok_or_else(|| invalid("target base_url has an unterminated IPv6 literal"))?;
        let port = if tail.is_empty() {
            443
        } else {
            let port_str = tail
                .strip_prefix(':')
                .ok_or_else(|| invalid("target base_url has invalid port syntax"))?;
            parse_port(port_str)?
        };
        (addr, port)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.contains(':') {
            return Err(invalid("IPv6 hosts in target base_url must be bracketed"));
        }
        (h, parse_port(port_str)?)
    } else {
        (authority, 443)
    };
    if host.is_empty() {
        return Err(invalid("target base_url host is empty"));
    }
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|_| invalid("target base_url host is not a valid DNS name or IP address"))?;
    Ok(ParsedTargetUrl {
        base_url: format!("https://{authority}"),
        authority: authority.to_owned(),
        host: host.to_owned(),
        port,
        server_name,
    })
}

fn parse_port(port_str: &str) -> Result<u16, Failure> {
    let port: u16 = port_str
        .parse()
        .map_err(|_| Failure::new("incus.input_invalid", "target base_url port is invalid"))?;
    if port == 0 {
        return Err(Failure::new(
            "incus.input_invalid",
            "target base_url port must be non-zero",
        ));
    }
    Ok(port)
}

fn parse_sha256_hex(raw: &str) -> Result<[u8; 32], Failure> {
    let cleaned: String = raw
        .chars()
        .filter(|c| *c != ':' && !c.is_ascii_whitespace())
        .collect();
    if cleaned.len() != 64 || !cleaned.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Failure::new(
            "incus.input_invalid",
            "server_cert_sha256 must be 64 hex characters",
        ));
    }
    let mut out = [0_u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let pair = &cleaned[idx * 2..idx * 2 + 2];
        *slot = u8::from_str_radix(pair, 16).map_err(|_| {
            Failure::new(
                "incus.input_invalid",
                "server_cert_sha256 contains invalid hex",
            )
        })?;
    }
    Ok(out)
}

fn verify_cert_sha256(cert_der: &[u8], expected_hex: &str) -> Result<(), Failure> {
    let expected = parse_sha256_hex(expected_hex)?;
    let actual = Sha256::digest(cert_der);
    let diff = actual
        .iter()
        .zip(expected.iter())
        .fold(0_u8, |acc, (a, b)| acc | (a ^ b));
    if diff != 0 {
        return Err(Failure::new(
            TLS_PIN_MISMATCH,
            "target server certificate SHA-256 fingerprint does not match expected pin",
        ));
    }
    Ok(())
}

#[derive(Debug)]
struct PinnedCertVerifier {
    expected_der: CertificateDer<'static>,
    algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
    pin_rejected: Arc<AtomicBool>,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if end_entity.as_ref() == self.expected_der.as_ref() {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            self.pin_rejected.store(true, Ordering::SeqCst);
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::Other(rustls::OtherError(Arc::new(
                    std::io::Error::other("peer server certificate does not match pinned cert"),
                ))),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

struct DeadlineTcpStream {
    stream: TcpStream,
    deadline: Instant,
}

impl DeadlineTcpStream {
    fn remaining(&self) -> std::io::Result<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
            .ok_or_else(|| ErrorKind::TimedOut.into())
    }
}

impl std::io::Read for DeadlineTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.set_read_timeout(Some(self.remaining()?))?;
        self.stream.read(buf)
    }
}

impl std::io::Write for DeadlineTcpStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.set_write_timeout(Some(self.remaining()?))?;
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

struct RemotePeer {
    target: ParsedTargetUrl,
    tls: Arc<ClientConfig>,
    pin_rejected: Arc<AtomicBool>,
    deadline: Instant,
}

impl RemotePeer {
    fn new(peer: &PeerTls<'_>, deadline: Instant) -> Result<Self, Failure> {
        let target = parse_target_url(peer.base_url)?;
        let server_cert =
            CertificateDer::from_pem_slice(peer.server_cert_pem.as_bytes()).map_err(|e| {
                Failure::new(
                    "incus.input_invalid",
                    format!("invalid target server_cert_pem: {e}"),
                )
            })?;
        if let Some(expected_sha256) = peer.server_cert_sha256 {
            verify_cert_sha256(server_cert.as_ref(), expected_sha256)?;
        }
        let client_certs: Vec<CertificateDer<'static>> =
            CertificateDer::pem_slice_iter(peer.client_cert_pem.as_bytes())
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| {
                    Failure::new(
                        "incus.input_invalid",
                        format!("invalid client_cert_pem: {e}"),
                    )
                })?;
        if client_certs.is_empty() {
            return Err(Failure::new(
                "incus.input_invalid",
                "client_cert_pem contains no certificate",
            ));
        }
        let client_key = PrivateKeyDer::from_pem_slice(peer.client_key_pem.as_bytes())
            .map_err(|_| Failure::new("incus.input_invalid", "invalid client_key_pem"))?;
        #[expect(
            deprecated,
            reason = "Use the same ring provider as the workspace TLS clients"
        )]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let pin_rejected = Arc::new(AtomicBool::new(false));
        let verifier = PinnedCertVerifier {
            expected_der: server_cert,
            algorithms: provider.signature_verification_algorithms,
            pin_rejected: Arc::clone(&pin_rejected),
        };
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| Failure::new("incus.input_invalid", format!("TLS setup failed: {e}")))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_auth_cert(client_certs, client_key)
            .map_err(|_| {
                Failure::new(
                    "incus.input_invalid",
                    "client_cert_pem and client_key_pem do not form a valid TLS client identity",
                )
            })?;
        Ok(Self {
            target,
            tls: Arc::new(config),
            pin_rejected,
            deadline,
        })
    }

    fn base_url(&self) -> &str {
        &self.target.base_url
    }

    fn remaining(&self) -> Option<Duration> {
        self.deadline
            .checked_duration_since(Instant::now())
            .filter(|left| !left.is_zero())
    }

    fn seconds_left(&self) -> u64 {
        self.remaining().map_or(1, |left| left.as_secs().max(1))
    }

    fn connect(&self) -> Result<StreamOwned<ClientConnection, DeadlineTcpStream>, Failure> {
        let left = self
            .remaining()
            .ok_or_else(|| Failure::new(TIMEOUT, "past the deadline before connecting"))?;
        let addrs: Vec<_> = (self.target.host.as_str(), self.target.port)
            .to_socket_addrs()
            .map_err(|e| {
                Failure::new(
                    API_FAILED,
                    format!("resolve {}: {e}", self.target.authority),
                )
            })?
            .collect();
        if addrs.is_empty() {
            return Err(Failure::new(
                API_FAILED,
                format!("resolve {}: no addresses", self.target.authority),
            ));
        }
        let mut last_err = None;
        let mut tcp = None;
        for addr in addrs {
            let Some(remaining) = self.remaining() else {
                return Err(Failure::new(
                    TIMEOUT,
                    format!("connect {}: past the deadline", self.target.authority),
                ));
            };
            match TcpStream::connect_timeout(&addr, remaining.min(left)) {
                Ok(stream) => {
                    tcp = Some(stream);
                    break;
                }
                Err(err) => last_err = Some(err),
            }
        }
        let Some(stream) = tcp else {
            let err = last_err.unwrap_or_else(|| std::io::Error::other("connection failed"));
            let code = if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                TIMEOUT
            } else {
                API_FAILED
            };
            return Err(Failure::new(
                code,
                format!("connect {}: {err}", self.target.authority),
            ));
        };
        let conn = ClientConnection::new(Arc::clone(&self.tls), self.target.server_name.clone())
            .map_err(|e| Failure::new(API_FAILED, format!("TLS client init: {e}")))?;
        Ok(StreamOwned::new(
            conn,
            DeadlineTcpStream {
                stream,
                deadline: self.deadline,
            },
        ))
    }

    fn exchange(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Vec<u8>, Failure> {
        self.pin_rejected.store(false, Ordering::SeqCst);
        let io_err = |error: std::io::Error| {
            if self.pin_rejected.load(Ordering::SeqCst) {
                return Failure::new(
                    TLS_PIN_MISMATCH,
                    format!("{method} {path}: peer server certificate did not match pinned cert"),
                );
            }
            let code = if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) {
                TIMEOUT
            } else {
                API_FAILED
            };
            Failure::new(code, format!("{method} {path}: {error}"))
        };
        let content = body.map(Value::to_string).unwrap_or_default();
        let mut stream = self.connect()?;
        write!(
            stream,
            "{method} {path} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            self.target.authority,
            content.len(),
        )
        .map_err(io_err)?;
        if !content.is_empty() {
            stream.write_all(content.as_bytes()).map_err(io_err)?;
        }
        stream.flush().map_err(io_err)?;

        let raw = read_http_response(&mut stream, method, path, &io_err)?;
        if self.remaining().is_none() {
            return Err(Failure::new(
                TIMEOUT,
                format!("{method} {path}: past the deadline"),
            ));
        }
        Ok(raw)
    }

    fn envelope(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<(u16, Value), Failure> {
        let raw = self.exchange(method, path, body)?;
        let failed = |detail: &str| Failure::new(API_FAILED, format!("{method} {path}: {detail}"));
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or_else(|| failed("an answer without headers"))?;
        let code = status(&raw).ok_or_else(|| failed("an answer without a status"))?;
        let envelope = serde_json::from_slice(&raw[split + 4..])
            .map_err(|_| failed("an answer that is not JSON"))?;
        Ok((code, envelope))
    }

    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Answer, Failure> {
        let raw = self.exchange(method, path, body)?;
        parse(&raw)
            .map(|(answer, _)| answer)
            .map_err(|detail| Failure::new(API_FAILED, format!("{method} {path}: {detail}")))
    }

    fn wait(&self, operation: &str) -> Result<(), Failure> {
        loop {
            let path = format!("{operation}/wait?timeout={}", self.seconds_left());
            let metadata = match self.request("GET", &path, None)? {
                Answer::Sync(metadata) => metadata,
                answer => {
                    return Err(Failure::new(API_FAILED, format!("GET {path}: {answer:?}")));
                }
            };
            match metadata["status_code"].as_u64() {
                Some(200) => return Ok(()),
                Some(100..=106) => {
                    if self.remaining().is_none() {
                        return Err(Failure::new(
                            TIMEOUT,
                            format!("{operation} still runs at the deadline"),
                        ));
                    }
                }
                _ => {
                    return Err(Failure::new(
                        API_FAILED,
                        format!(
                            "{operation}: {} {}",
                            metadata["status"].as_str().unwrap_or("failed"),
                            metadata["err"].as_str().unwrap_or("")
                        ),
                    ));
                }
            }
        }
    }

    fn cancel_best_effort(&self, operation: &str) {
        let _ = self.exchange("DELETE", operation, None);
    }
}

fn read_http_response<R, F>(
    reader: &mut R,
    method: &str,
    path: &str,
    map_io: &F,
) -> Result<Vec<u8>, Failure>
where
    R: std::io::Read,
    F: Fn(std::io::Error) -> Failure,
{
    let mut raw = Vec::new();
    let mut buf = [0_u8; 8192];
    let split = loop {
        let read = reader.read(&mut buf).map_err(map_io)?;
        if read == 0 {
            return Err(Failure::new(
                API_FAILED,
                format!("{method} {path}: connection closed before HTTP headers"),
            ));
        }
        raw.extend_from_slice(&buf[..read]);
        if raw.len() > MAX_ANSWER {
            return Err(Failure::new(
                API_FAILED,
                format!("{method} {path}: an answer over {MAX_ANSWER} bytes"),
            ));
        }
        if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
    };
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|_| Failure::new(API_FAILED, format!("{method} {path}: non-UTF-8 headers")))?;
    let content_length = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse::<usize>().ok())
            .flatten()
    });
    if let Some(length) = content_length {
        let total = split
            .checked_add(4)
            .and_then(|start| start.checked_add(length))
            .ok_or_else(|| {
                Failure::new(
                    API_FAILED,
                    format!("{method} {path}: Content-Length overflows buffer"),
                )
            })?;
        if total > MAX_ANSWER {
            return Err(Failure::new(
                API_FAILED,
                format!("{method} {path}: an answer over {MAX_ANSWER} bytes"),
            ));
        }
        while raw.len() < total {
            let read = reader.read(&mut buf).map_err(map_io)?;
            if read == 0 {
                return Err(Failure::new(
                    API_FAILED,
                    format!("{method} {path}: truncated body"),
                ));
            }
            raw.extend_from_slice(&buf[..read]);
        }
        raw.truncate(total);
        return Ok(raw);
    }
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&buf[..read]);
                if raw.len() > MAX_ANSWER {
                    return Err(Failure::new(
                        API_FAILED,
                        format!("{method} {path}: an answer over {MAX_ANSWER} bytes"),
                    ));
                }
            }
            Err(err) => return Err(map_io(err)),
        }
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;
    use std::net::TcpListener;
    use std::sync::Mutex;

    use rcgen::{CertificateParams, KeyPair};
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{DistinguishedName, ServerConfig, ServerConnection};

    use super::*;
    use crate::fake::Fake;

    #[derive(Debug)]
    struct PinnedClientCertVerifier {
        expected_der: CertificateDer<'static>,
        algorithms: rustls::crypto::WebPkiSupportedAlgorithms,
    }

    impl ClientCertVerifier for PinnedClientCertVerifier {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            if end_entity.as_ref() == self.expected_der.as_ref() {
                Ok(ClientCertVerified::assertion())
            } else {
                Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::UnknownIssuer,
                ))
            }
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.algorithms.supported_schemes()
        }
    }

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    struct TestCert {
        cert_pem: String,
        key_pem: String,
        sha256_hex: String,
    }

    fn make_self_signed_cert(sans: Vec<String>) -> TestCert {
        let key = KeyPair::generate().expect("key pair");
        let mut params = CertificateParams::new(sans).expect("cert params");
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.extended_key_usages = vec![
            rcgen::ExtendedKeyUsagePurpose::ServerAuth,
            rcgen::ExtendedKeyUsagePurpose::ClientAuth,
        ];
        let cert = params.self_signed(&key).expect("self-signed cert");
        let digest = Sha256::digest(cert.der().as_ref());
        let sha256_hex = digest.iter().fold(String::new(), |mut acc, b| {
            use std::fmt::Write as _;
            let _ = write!(acc, "{b:02x}");
            acc
        });
        TestCert {
            cert_pem: cert.pem(),
            key_pem: key.serialize_pem(),
            sha256_hex,
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedHttpsCall {
        method: String,
        target: String,
        body: Value,
    }

    struct HttpsTargetState {
        calls: Vec<RecordedHttpsCall>,
        post_status: u16,
        post_error: Option<String>,
        wait_error: Option<String>,
        secrets: BTreeMap<String, String>,
        operation_id: String,
    }

    struct FakeHttpsTarget {
        base_url: String,
        state: Arc<Mutex<HttpsTargetState>>,
        server_cert: TestCert,
        client_cert: TestCert,
    }

    impl FakeHttpsTarget {
        fn start(post_status: u16, post_error: Option<&str>, wait_error: Option<&str>) -> Self {
            let server_cert = make_self_signed_cert(vec!["127.0.0.1".into()]);
            let client_cert = make_self_signed_cert(vec!["worker-client".into()]);

            let client_der = CertificateDer::from_pem_slice(client_cert.cert_pem.as_bytes())
                .expect("client cert der");

            #[expect(
                deprecated,
                reason = "Use the same ring provider as the workspace TLS clients"
            )]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let client_verifier = Arc::new(PinnedClientCertVerifier {
                expected_der: client_der,
                algorithms: provider.signature_verification_algorithms,
            });

            let server_der = CertificateDer::from_pem_slice(server_cert.cert_pem.as_bytes())
                .expect("server cert der");
            let server_key = PrivateKeyDer::from_pem_slice(server_cert.key_pem.as_bytes())
                .expect("server key der");
            let server_config = Arc::new(
                ServerConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .expect("protocol versions")
                    .with_client_cert_verifier(client_verifier)
                    .with_single_cert(vec![server_der], server_key)
                    .expect("server tls config"),
            );

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind tls test listener");
            let addr = listener.local_addr().expect("local addr");
            let mut secrets = BTreeMap::new();
            secrets.insert("control".into(), "ctrlsecret11111111".into());
            secrets.insert("fs".into(), "fssecret22222222".into());
            let state = Arc::new(Mutex::new(HttpsTargetState {
                calls: Vec::new(),
                post_status,
                post_error: post_error.map(str::to_owned),
                wait_error: wait_error.map(str::to_owned),
                secrets,
                operation_id: "11111111-2222-3333-4444-555555555555".into(),
            }));
            let shared = Arc::clone(&state);
            std::thread::spawn(move || {
                for incoming in listener.incoming() {
                    let Ok(tcp) = incoming else { return };
                    let cfg = Arc::clone(&server_config);
                    let st = Arc::clone(&shared);
                    std::thread::spawn(move || serve_https(tcp, cfg, &st));
                }
            });
            Self {
                base_url: format!("https://127.0.0.1:{}", addr.port()),
                state,
                server_cert,
                client_cert,
            }
        }

        fn peer_tls(&self) -> PeerTls<'_> {
            PeerTls {
                base_url: &self.base_url,
                client_cert_pem: &self.client_cert.cert_pem,
                client_key_pem: &self.client_cert.key_pem,
                server_cert_pem: &self.server_cert.cert_pem,
                server_cert_sha256: Some(&self.server_cert.sha256_hex),
            }
        }

        fn calls(&self) -> Vec<RecordedHttpsCall> {
            self.state.lock().expect("target state").calls.clone()
        }
    }

    fn serve_https(tcp: TcpStream, config: Arc<ServerConfig>, state: &Mutex<HttpsTargetState>) {
        let Ok(conn) = ServerConnection::new(config) else {
            return;
        };
        let mut tls = StreamOwned::new(conn, tcp);
        let mut raw = Vec::new();
        let mut buf = [0_u8; 4096];
        let (head, body) = loop {
            let Ok(read) = tls.read(&mut buf) else {
                return;
            };
            if read == 0 {
                return;
            }
            raw.extend_from_slice(&buf[..read]);
            if let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..split]).into_owned();
                let len: usize = head
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while raw.len() < split + 4 + len {
                    let Ok(n) = tls.read(&mut buf) else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    raw.extend_from_slice(&buf[..n]);
                }
                break (head, raw[split + 4..split + 4 + len].to_vec());
            }
        };
        let line = head.lines().next().unwrap_or_default();
        let mut parts = line.split(' ');
        let method = parts.next().unwrap_or_default().to_owned();
        let target = parts.next().unwrap_or_default().to_owned();
        let body_json: Value = if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap_or(Value::Null)
        };
        let (code, envelope) = {
            let mut st = state.lock().expect("target state");
            st.calls.push(RecordedHttpsCall {
                method: method.clone(),
                target: target.clone(),
                body: body_json,
            });
            if method == "POST" {
                if let Some(err) = &st.post_error {
                    (
                        st.post_status,
                        json!({"type": "error", "error_code": st.post_status, "error": err}),
                    )
                } else {
                    let op = format!("/1.0/operations/{}", st.operation_id);
                    (
                        202,
                        json!({
                            "type": "async",
                            "status": "Operation created",
                            "status_code": 100,
                            "operation": op,
                            "metadata": {
                                "id": st.operation_id,
                                "class": "websocket",
                                "status": "Running",
                                "status_code": 103,
                                "metadata": st.secrets,
                            },
                        }),
                    )
                }
            } else if method == "GET" && target.contains("/wait") {
                match &st.wait_error {
                    Some(err) => (
                        200,
                        json!({
                            "type": "sync",
                            "status": "Success",
                            "status_code": 200,
                            "metadata": {
                                "id": st.operation_id,
                                "status": "Failure",
                                "status_code": 400,
                                "err": err,
                            },
                        }),
                    ),
                    None => (
                        200,
                        json!({
                            "type": "sync",
                            "status": "Success",
                            "status_code": 200,
                            "metadata": {
                                "id": st.operation_id,
                                "status": "Success",
                                "status_code": 200,
                                "err": "",
                            },
                        }),
                    ),
                }
            } else if method == "DELETE" {
                (
                    200,
                    json!({"type": "sync", "status": "Success", "status_code": 200, "metadata": {}}),
                )
            } else {
                (
                    404,
                    json!({"type": "error", "error_code": 404, "error": "not found"}),
                )
            }
        };
        let payload = envelope.to_string();
        let response = format!(
            "HTTP/1.0 {code} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
            payload.len()
        );
        let _ = tls.write_all(response.as_bytes());
        let _ = tls.flush();
    }

    #[test]
    fn custom_volume_snapshots_create_list_and_delete() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-releases/volumes/custom/workspace-stage-7?project=orbit-prod",
            json!({"name": "workspace-stage-7", "type": "custom", "content_type": "filesystem"}),
        );
        let local = Local::at(&fake.socket());

        assert_eq!(
            local
                .volume_snapshot_list(
                    "orbit-prod",
                    "orbit-releases",
                    "workspace-stage-7",
                    deadline()
                )
                .unwrap(),
            Vec::<String>::new(),
        );

        local
            .volume_snapshot_create(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-7",
                "rev-aaa111",
                deadline(),
            )
            .unwrap();
        local
            .volume_snapshot_create(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-7",
                "rev-bbb222",
                deadline(),
            )
            .unwrap();

        assert_eq!(
            local
                .volume_snapshot_list(
                    "orbit-prod",
                    "orbit-releases",
                    "workspace-stage-7",
                    deadline()
                )
                .unwrap(),
            vec!["rev-aaa111".to_owned(), "rev-bbb222".to_owned()],
        );

        local
            .volume_snapshot_delete(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-7",
                "rev-aaa111",
                deadline(),
            )
            .unwrap();
        // Deleting an already-absent snapshot is idempotent (HTTP 404 -> Ok).
        local
            .volume_snapshot_delete(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-7",
                "rev-aaa111",
                deadline(),
            )
            .unwrap();

        assert_eq!(
            local
                .volume_snapshot_list(
                    "orbit-prod",
                    "orbit-releases",
                    "workspace-stage-7",
                    deadline()
                )
                .unwrap(),
            vec!["rev-bbb222".to_owned()],
        );

        local
            .volume_snapshot_rename(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-7",
                "rev-bbb222",
                "rev-ccc333",
                deadline(),
            )
            .unwrap();
        assert_eq!(
            local
                .volume_snapshot_list(
                    "orbit-prod",
                    "orbit-releases",
                    "workspace-stage-7",
                    deadline()
                )
                .unwrap(),
            vec!["rev-ccc333".to_owned()],
        );

        // Rejects invalid resource names before making any request.
        let err = local
            .volume_snapshot_create(
                "orbit-prod",
                "orbit-releases",
                "bad/vol",
                "snap0",
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, "incus.input_invalid");
    }

    /// A nested default is staged from another project's paired volume snapshot into its own project and pool.
    #[test]
    fn volume_copy_from_takes_one_snapshot_of_another_project() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-instances/volumes/custom/inner-orbit-base?project=orbit-instances-nested",
            json!({"name": "inner-orbit-base", "type": "custom", "content_type": "filesystem"}),
        );
        let local = Local::at(&fake.socket());
        local
            .volume_snapshot_create(
                "orbit-instances-nested",
                "orbit-instances",
                "inner-orbit-base",
                "base-20261212-0900-abc",
                deadline(),
            )
            .unwrap();
        local
            .volume_copy_from(
                "orbit-instances-nested",
                "orbit-instances",
                "inner-orbit-base/base-20261212-0900-abc",
                "orbit-instances",
                "fast",
                "inner-7",
                deadline(),
            )
            .unwrap();
        let post = fake
            .calls()
            .into_iter()
            .rfind(|c| c.method == "POST")
            .expect("copy request");
        assert_eq!(
            post.target,
            "/1.0/storage-pools/fast/volumes/custom?project=orbit-instances"
        );
        assert_eq!(post.body["source"]["project"], "orbit-instances-nested");
        assert_eq!(post.body["source"]["volume_only"], true);
        // A whole volume (with every snapshot) is not a stage source.
        assert!(local
            .volume_copy_from(
                "p",
                "a",
                "inner-orbit-base",
                "q",
                "b",
                "inner-8",
                deadline()
            )
            .is_err());
    }

    #[test]
    fn volume_copy_local_clones_from_snapshot_and_whole_volume() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/storage-pools/orbit-releases/volumes/custom/workspace-stage-42?project=orbit-prod",
            json!({"name": "workspace-stage-42", "type": "custom", "content_type": "filesystem"}),
        );
        let local = Local::at(&fake.socket());
        local
            .volume_snapshot_create(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-42",
                "rev-abc123",
                deadline(),
            )
            .unwrap();

        // CoW clone writable workspace volume from a received snapshot.
        local
            .volume_copy_local(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-42/rev-abc123",
                "workspace-42-rev-abc123",
                VolumeCopyScope::VolumeOnly,
                deadline(),
            )
            .unwrap();

        // Copy an entire volume with its snapshots preserved.
        local
            .volume_copy_local(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-42",
                "workspace-stage-42-backup",
                VolumeCopyScope::WithSnapshots,
                deadline(),
            )
            .unwrap();

        let calls = fake.calls();
        let snap_copy = calls
            .iter()
            .find(|c| c.method == "POST" && c.body["name"] == "workspace-42-rev-abc123")
            .expect("snapshot copy call");
        assert_eq!(
            snap_copy.target,
            "/1.0/storage-pools/orbit-releases/volumes/custom?project=orbit-prod"
        );
        assert_eq!(
            snap_copy.body,
            json!({
                "name": "workspace-42-rev-abc123",
                "type": "custom",
                "content_type": "filesystem",
                "source": {
                    "type": "copy",
                    "pool": "orbit-releases",
                    "name": "workspace-stage-42/rev-abc123",
                    "volume_only": true,
                },
            })
        );

        let full_copy = calls
            .iter()
            .find(|c| c.method == "POST" && c.body["name"] == "workspace-stage-42-backup")
            .expect("full volume copy call");
        assert_eq!(full_copy.body["source"]["volume_only"], json!(false));
        assert_eq!(
            full_copy.body["source"]["name"],
            json!("workspace-stage-42")
        );

        // Missing source snapshot fails cleanly.
        let err = local
            .volume_copy_local(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-42/does-not-exist",
                "workspace-42-missing",
                VolumeCopyScope::VolumeOnly,
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, API_FAILED);

        // Multi-slash source is rejected upfront.
        let err = local
            .volume_copy_local(
                "orbit-prod",
                "orbit-releases",
                "a/b/c",
                "workspace-42-bad",
                VolumeCopyScope::VolumeOnly,
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, "incus.input_invalid");
    }

    /// An Incus 7.8 whose restricted project holds the staging volume and lists no migration server.
    fn push_source() -> Fake {
        let fake = Fake::new();
        fake.insert(
            "/1.0",
            json!({"api_extensions": ["projects_restricted_migrations_servers"]}),
        );
        fake.insert(
            "/1.0/projects/orbit-prod",
            json!({"name": "orbit-prod", "description": "", "config": {"restricted": "true"}}),
        );
        fake.insert(
            "/1.0/storage-pools/orbit-releases/volumes/custom/workspace-stage-9?project=orbit-prod",
            json!({"name": "workspace-stage-9", "type": "custom", "content_type": "filesystem"}),
        );
        fake
    }

    /// The calls of the push itself, after those that let the project reach the target.
    fn push_calls(fake: &Fake) -> Vec<crate::fake::Call> {
        fake.calls()
            .into_iter()
            .filter(|call| call.method == "POST" || call.target.starts_with("/1.0/operations/"))
            .collect()
    }

    #[test]
    fn volume_push_refresh_executes_two_hop_mtls_migration_and_waits_on_both_sides() {
        let source_fake = push_source();
        let target_fake = FakeHttpsTarget::start(202, None, None);
        let local = Local::at(&source_fake.socket());
        let peer = target_fake.peer_tls();

        // Debug must never leak client private key material.
        let debug = format!("{peer:?}");
        assert!(debug.contains("<redacted>"), "{debug}");
        assert!(!debug.contains("BEGIN PRIVATE KEY"), "{debug}");

        local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &peer,
                },
                deadline(),
            )
            .unwrap();

        // Verify Step 1 (target HTTPS POST) + Step 3 (target HTTPS wait).
        let target_calls = target_fake.calls();
        assert_eq!(target_calls.len(), 2, "{target_calls:?}");
        assert_eq!(target_calls[0].method, "POST");
        assert_eq!(
            target_calls[0].target,
            "/1.0/storage-pools/orbit-releases/volumes/custom?project=orbit-prod"
        );
        assert_eq!(
            target_calls[0].body,
            json!({
                "name": "workspace-stage-9",
                "type": "custom",
                "content_type": "filesystem",
                "source": {
                    "type": "migration",
                    "mode": "push",
                    "refresh": true,
                    "volume_only": false,
                },
            })
        );
        assert_eq!(target_calls[1].method, "GET");
        assert!(
            target_calls[1]
                .target
                .starts_with("/1.0/operations/11111111-2222-3333-4444-555555555555/wait?timeout="),
            "{:?}",
            target_calls[1].target
        );

        // Verify Step 2 (source Unix POST) + Step 3 (source Unix wait).
        let source_calls = push_calls(&source_fake);
        assert_eq!(source_calls.len(), 2, "{source_calls:?}");
        assert_eq!(source_calls[0].method, "POST");
        assert_eq!(
            source_calls[0].target,
            "/1.0/storage-pools/orbit-releases/volumes/custom/workspace-stage-9?project=orbit-prod"
        );
        let expected_op_url = format!(
            "{}/1.0/operations/11111111-2222-3333-4444-555555555555",
            target_fake.base_url
        );
        assert_eq!(
            source_calls[0].body,
            json!({
                "name": "workspace-stage-9",
                "pool": "orbit-releases",
                "migration": true,
                "volume_only": false,
                "target": {
                    "operation": expected_op_url,
                    "certificate": target_fake.server_cert.cert_pem,
                    "secrets": {
                        "control": "ctrlsecret11111111",
                        "fs": "fssecret22222222",
                    },
                },
            })
        );
        assert!(
            !expected_op_url.contains("?project="),
            "target.operation must not append ?project="
        );
        assert_eq!(source_calls[1].method, "GET");
        assert!(
            source_calls[1].target.contains("/1.0/operations/")
                && source_calls[1].target.contains("/wait?timeout="),
            "{:?}",
            source_calls[1].target
        );

        // The restricted project now lists the server as the authority of that operation URL, and nothing else changed.
        let project = source_fake
            .doc("/1.0/projects/orbit-prod")
            .expect("project");
        assert_eq!(
            project["config"],
            json!({
                "restricted": "true",
                "restricted.migrations.servers":
                    target_fake.base_url.strip_prefix("https://").expect("https"),
            })
        );
    }

    #[test]
    fn volume_push_refresh_opens_no_target_operation_when_the_project_refuses_the_server() {
        let source_fake = push_source();
        source_fake.fail_next(
            "PUT",
            "/1.0/projects/orbit-prod",
            crate::fake::Fault::Refused(403),
        );
        let target_fake = FakeHttpsTarget::start(202, None, None);
        let err = Local::at(&source_fake.socket())
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &target_fake.peer_tls(),
                },
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, API_FAILED);
        assert_eq!(target_fake.calls(), Vec::new());
        assert_eq!(push_calls(&source_fake), Vec::new());
    }

    #[test]
    fn volume_push_refresh_rejects_pinned_cert_and_fingerprint_mismatches() {
        let source_fake = push_source();
        let target_fake = FakeHttpsTarget::start(202, None, None);
        let local = Local::at(&source_fake.socket());

        // 1) Wrong SHA-256 fingerprint pin fails before any network call.
        let wrong_fp = "00".repeat(32);
        let bad_fp_peer = PeerTls {
            server_cert_sha256: Some(&wrong_fp),
            ..target_fake.peer_tls()
        };
        let err = local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &bad_fp_peer,
                },
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, TLS_PIN_MISMATCH);
        assert_eq!(target_fake.calls(), Vec::new());

        // 2) Different pinned server cert fails during TLS handshake before any HTTP request lands.
        let other_cert = make_self_signed_cert(vec!["127.0.0.1".into()]);
        let mismatched_cert_peer = PeerTls {
            server_cert_pem: &other_cert.cert_pem,
            server_cert_sha256: Some(&other_cert.sha256_hex),
            ..target_fake.peer_tls()
        };
        let err = local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &mismatched_cert_peer,
                },
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, TLS_PIN_MISMATCH);
        assert_eq!(target_fake.calls(), Vec::new());

        // 3) Colon-separated uppercase fingerprint matches cleanly.
        let colon_upper_fp = target_fake
            .server_cert
            .sha256_hex
            .as_bytes()
            .chunks(2)
            .map(|c| std::str::from_utf8(c).unwrap().to_ascii_uppercase())
            .collect::<Vec<_>>()
            .join(":");
        let formatted_fp_peer = PeerTls {
            server_cert_sha256: Some(&colon_upper_fp),
            ..target_fake.peer_tls()
        };
        local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &formatted_fp_peer,
                },
                deadline(),
            )
            .unwrap();
    }

    #[test]
    fn volume_push_refresh_propagates_errors_cancels_target_and_scrubs_secrets() {
        // 1) Target Step 1 refusal stops immediately without calling source.
        let source_fake = push_source();
        let refused_target = FakeHttpsTarget::start(403, Some("not authorized"), None);
        let local = Local::at(&source_fake.socket());
        let peer = refused_target.peer_tls();
        let err = local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &peer,
                },
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, API_FAILED);
        assert!(err.detail.contains("not authorized"), "{err}");
        assert_eq!(push_calls(&source_fake), Vec::new());

        // 2) Source Step 2 refusal cancels dangling target op and scrubs leaked secret text.
        let target_ok = FakeHttpsTarget::start(202, None, None);
        source_fake
            .set_volume_migration_refuse(Some((500, "failed dialing with ctrlsecret11111111")));
        let peer_ok = target_ok.peer_tls();
        let err = local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &peer_ok,
                },
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, API_FAILED);
        assert!(!err.detail.contains("ctrlsecret11111111"), "{err}");
        assert!(err.detail.contains("<secret>"), "{err}");
        assert!(
            target_ok.calls().iter().any(|c| c.method == "DELETE"
                && c.target == "/1.0/operations/11111111-2222-3333-4444-555555555555"),
            "expected best-effort target op cancel: {:?}",
            target_ok.calls()
        );

        // 3) Source async wait failure propagates clearly.
        source_fake.set_volume_migration_refuse(None);
        source_fake.set_volume_migration_error(Some("btrfs send exited 1"));
        let target_ok2 = FakeHttpsTarget::start(202, None, None);
        let peer_ok2 = target_ok2.peer_tls();
        let err = local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &peer_ok2,
                },
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, API_FAILED);
        assert!(err.detail.contains("source migration failed"), "{err}");
        assert!(err.detail.contains("btrfs send exited 1"), "{err}");

        // 4) Target async wait failure propagates clearly.
        source_fake.set_volume_migration_error(None);
        let target_fail = FakeHttpsTarget::start(202, None, Some("btrfs receive: no space left"));
        let peer_fail = target_fail.peer_tls();
        let err = local
            .volume_push_refresh(
                &VolumePushRefresh {
                    source_project: "orbit-prod",
                    source_pool: "orbit-releases",
                    source_volume: "workspace-stage-9",
                    target_project: "orbit-prod",
                    target_pool: "orbit-releases",
                    target_volume: "workspace-stage-9",
                    target: &peer_fail,
                },
                deadline(),
            )
            .unwrap_err();
        assert_eq!(err.code, API_FAILED);
        assert!(err.detail.contains("target migration failed"), "{err}");
        assert!(err.detail.contains("no space left"), "{err}");
    }

    #[test]
    fn volume_names_lists_custom_volumes_and_skips_snapshot_urls() {
        let fake = Fake::new();
        fake.insert(
            "/1.0/projects/orbit-prod",
            json!({"name": "orbit-prod", "config": {"features.storage.volumes": "true"}}),
        );
        let local = Local::at(&fake.socket());
        assert_eq!(
            local
                .volume_names("orbit-prod", "orbit-releases", deadline())
                .unwrap(),
            Vec::<String>::new()
        );
        crate::volume_ensure(&Input {
            socket: Some(fake.socket()),
            project: "orbit-prod".into(),
            pool: "orbit-releases".into(),
            name: "workspace-stage-7".into(),
            state: State::Present,
            timeout_ms: 5_000,
            config: BTreeMap::new(),
            with_snapshots: false,
        })
        .unwrap();
        crate::volume_ensure(&Input {
            socket: Some(fake.socket()),
            project: "orbit-prod".into(),
            pool: "orbit-releases".into(),
            name: "workspace-7-aaaaaaaaaaaa".into(),
            state: State::Present,
            timeout_ms: 5_000,
            config: BTreeMap::new(),
            with_snapshots: false,
        })
        .unwrap();
        local
            .volume_snapshot_create(
                "orbit-prod",
                "orbit-releases",
                "workspace-stage-7",
                "aaaaaaaaaaaa",
                deadline(),
            )
            .unwrap();
        let names = local
            .volume_names("orbit-prod", "orbit-releases", deadline())
            .unwrap();
        assert_eq!(
            names,
            vec![
                "workspace-7-aaaaaaaaaaaa".to_owned(),
                "workspace-stage-7".to_owned()
            ]
        );
    }
}
