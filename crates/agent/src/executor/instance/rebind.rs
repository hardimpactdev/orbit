//! The files inside a development container that name its node: the egress proxy in the runtime environment and apt,
//! FrankenPHP's trusted proxy, and the mail proxies' target. Each node picks its own Instance bridge subnet and keeps
//! where its development mail goes, and the Instance image bakes the values of the node it was built on, so a container
//! made or imported elsewhere names another node. [`rewrite`] writes them for this node while the container is stopped,
//! before each boot of a development container (create, a wake that boots, a transfer's import) and with the web folders on a
//! transfer's import and a seed archive's first start, so a boot reads only this node's values and nothing restarts.

use std::net::Ipv4Addr;
use std::time::{Duration, Instant};

use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use orbit_proto::MailTarget;

use super::super::roles::{Settings, egress, instances, mailpit};
use super::render::{self, Names, Web};
use super::{bridge_gateway, incus, mail};
use crate::executor::Context;

/// Removes a legacy regular `/home/agent/.orbit-model.env` without touching symlinks or directories.
pub(super) fn remove_legacy_model_env(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let legacy = orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::LEGACY_MODEL_ENV)
        .map_err(incus::incus_error)?;
    match client
        .stat_file(legacy, deadline)
        .map_err(incus::incus_error)?
    {
        Some(info) if info.kind == orbit_incus::FileKind::File => client
            .delete_file(legacy, deadline)
            .map_err(incus::incus_error),
        _ => Ok(false),
    }
}

/// The largest Codex user configuration [`remove_obsolete_codex_provider`] reads.
const CODEX_USER_CONFIG_MAX: usize = 1024 * 1024;

/// Where [`remove_obsolete_codex_provider`] keeps the original user configuration until the migrated one is in place.
const CODEX_USER_BACKUP: &str = "/home/agent/.codex/config.toml.orbit-backup";

/// The comment that ends a backup, followed by the SHA-256 of the configuration before it. A backup whose write was cut
/// short lacks it, so only a complete backup is ever restored or taken as proof.
const BACKUP_MARK: &str =
    "# Orbit's copy of ~/.codex/config.toml from before it removed an obsolete provider. sha256=";
const BACKUP_TRAILER_LEN: usize = 1 + BACKUP_MARK.len() + 64 + 1;

/// Removes the obsolete Orbit provider that earlier Instance images left in Codex's user configuration
/// ([`orbit_ai_forwarder::without_obsolete_codex_provider`]), keeping the file's other settings, owner and mode. Only a
/// regular file in a real `~/.codex` folder is read; a link or anything else stays untouched. Answers whether it
/// changed the file.
///
/// In a stopped container Incus removes and rewrites a file in place, so a failed write can leave it partial or empty.
/// The original is therefore first kept as [`CODEX_USER_BACKUP`], read back whole, and only then is the configuration
/// written and read back; the backup goes last. A backup found on a later sync is settled by [`settle`].
pub(super) fn remove_obsolete_codex_provider(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    deadline: Instant,
) -> Result<bool, String> {
    let path = |path| orbit_incus::FilePath::new(project, name, path).map_err(incus::incus_error);
    let folder = path(orbit_ai_forwarder::CODEX_USER_DIR)?;
    let file = path(orbit_ai_forwarder::CODEX_USER_CONFIG)?;
    let backup = path(CODEX_USER_BACKUP)?;
    let kind = |path| {
        client
            .stat_file(path, deadline)
            .map(|info| info.map(|info| info.kind))
            .map_err(incus::incus_error)
    };
    if kind(folder)? != Some(orbit_incus::FileKind::Directory) {
        return Ok(false);
    }
    match kind(backup)? {
        None => {}
        Some(orbit_incus::FileKind::File) => {
            if !settle_codex_user_backup(client, file, backup, deadline)? {
                return Ok(false);
            }
        }
        Some(_) => return Ok(keep_backup("the backup is not a regular file")),
    }
    if kind(file)? != Some(orbit_incus::FileKind::File) {
        return Ok(false);
    }
    let Some(held) = read_capped(client, file, CODEX_USER_CONFIG_MAX, deadline)? else {
        return Ok(false);
    };
    let Some(migrated) = migrated(&held.bytes) else {
        return Ok(false);
    };
    let kept = backup_bytes(&held.bytes);
    client
        .publish_file(backup, held.owner, &kept, deadline)
        .map_err(incus::incus_error)?;
    expect_held(client, backup, &kept, held.owner, deadline)?;
    let note = |error: String| {
        format!("{error}; the earlier Codex user configuration is kept at {CODEX_USER_BACKUP}")
    };
    client
        .publish_file(file, held.owner, migrated.as_bytes(), deadline)
        .map_err(|error| note(incus::incus_error(error)))?;
    expect_held(client, file, migrated.as_bytes(), held.owner, deadline).map_err(note)?;
    client
        .delete_file(backup, deadline)
        .map_err(incus::incus_error)?;
    Ok(true)
}

/// The user configuration without the obsolete provider, when it has one.
fn migrated(config: &[u8]) -> Option<String> {
    std::str::from_utf8(config)
        .ok()
        .and_then(orbit_ai_forwarder::without_obsolete_codex_provider)
}

/// The backup of `original`: its bytes and the closing [`BACKUP_MARK`] line with their digest.
fn backup_bytes(original: &[u8]) -> Vec<u8> {
    let mut kept = original.to_vec();
    kept.extend_from_slice(format!("\n{BACKUP_MARK}{:x}\n", Sha256::digest(original)).as_bytes());
    kept
}

/// The configuration a complete backup holds, or `None` for a cut-short or foreign one.
fn backup_original(kept: &[u8]) -> Option<&[u8]> {
    let original = &kept[..kept.len().checked_sub(BACKUP_TRAILER_LEN)?];
    (backup_bytes(original) == kept).then_some(original)
}

/// A file's bytes and owner.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    bytes: Vec<u8>,
    owner: orbit_incus::FileOwner,
}

/// What a backup found beside the user configuration calls for.
#[derive(Debug, PartialEq, Eq)]
enum Settle {
    /// The configuration is gone: put the complete backup's original back.
    Restore(Vec<u8>),
    /// The configuration is complete (the original or the migrated one, with the backup's owner and mode), or the
    /// backup is a cut-short copy of the configuration as it is: the backup holds nothing more.
    Drop,
    /// Anything else (a partial or edited configuration, a cut-short backup without the configuration it copied, a
    /// file Orbit did not write): both stay, for the user to settle.
    Keep(&'static str),
}

fn settle(kept: &Held, installed: Option<&Held>) -> Settle {
    match (backup_original(&kept.bytes), installed) {
        (Some(original), None) => Settle::Restore(original.to_vec()),
        (Some(original), Some(held)) => {
            let complete = held.bytes == original
                || migrated(original).is_some_and(|migrated| migrated.as_bytes() == held.bytes);
            if complete && held.owner == kept.owner {
                Settle::Drop
            } else {
                Settle::Keep("the configuration differs from the original and the migrated one")
            }
        }
        (None, Some(held))
            if held.owner == kept.owner && backup_bytes(&held.bytes).starts_with(&kept.bytes) =>
        {
            Settle::Drop
        }
        (None, _) => Settle::Keep("the backup is incomplete or not Orbit's"),
    }
}

/// Settles a backup an interrupted migration left ([`settle`]). Answers whether the migration may go on: the backup is
/// gone and the configuration is complete.
fn settle_codex_user_backup(
    client: &orbit_incus::Local,
    file: orbit_incus::FilePath<'_>,
    backup: orbit_incus::FilePath<'_>,
    deadline: Instant,
) -> Result<bool, String> {
    let Some(kept) = read_capped(
        client,
        backup,
        CODEX_USER_CONFIG_MAX + BACKUP_TRAILER_LEN,
        deadline,
    )?
    else {
        return Ok(keep_backup("the backup is too large"));
    };
    let installed = match client
        .stat_file(file, deadline)
        .map_err(incus::incus_error)?
    {
        None => None,
        Some(info) if info.kind == orbit_incus::FileKind::File => {
            match read_capped(client, file, CODEX_USER_CONFIG_MAX, deadline)? {
                Some(held) => Some(held),
                None => return Ok(keep_backup("the configuration is too large")),
            }
        }
        Some(_) => return Ok(keep_backup("the configuration is not a regular file")),
    };
    match settle(&kept, installed.as_ref()) {
        Settle::Restore(original) => {
            client
                .publish_file(file, kept.owner, &original, deadline)
                .map_err(incus::incus_error)?;
            expect_held(client, file, &original, kept.owner, deadline)?;
        }
        Settle::Drop => {}
        Settle::Keep(reason) => return Ok(keep_backup(reason)),
    }
    client
        .delete_file(backup, deadline)
        .map_err(incus::incus_error)?;
    Ok(true)
}

/// Leaves the configuration and its backup as they are and says why. Answers false: the migration does not go on.
fn keep_backup(reason: &str) -> bool {
    tracing::warn!(
        backup = CODEX_USER_BACKUP,
        reason,
        "Codex user configuration left beside Orbit's backup; remove the backup once the configuration is right"
    );
    false
}

/// Outcome of reading a regular file up to a byte limit.
enum CappedRead {
    Missing,
    TooLarge,
    Held(Held),
}

/// `path`'s bytes and owner, distinguishing an absent file from one larger than `limit` bytes.
fn read_capped_checked(
    client: &orbit_incus::Local,
    path: orbit_incus::FilePath<'_>,
    limit: usize,
    deadline: Instant,
) -> Result<CappedRead, String> {
    let mut held = Capped {
        bytes: Vec::new(),
        limit,
        over: false,
    };
    let Some(owner) = client
        .get_file(path, &mut held, deadline)
        .map_err(incus::incus_error)?
    else {
        return Ok(CappedRead::Missing);
    };
    if held.over {
        return Ok(CappedRead::TooLarge);
    }
    Ok(CappedRead::Held(Held {
        bytes: held.bytes,
        owner,
    }))
}

/// `path`'s bytes and owner, or `None` when it is missing or holds more than `limit` bytes.
fn read_capped(
    client: &orbit_incus::Local,
    path: orbit_incus::FilePath<'_>,
    limit: usize,
    deadline: Instant,
) -> Result<Option<Held>, String> {
    match read_capped_checked(client, path, limit, deadline)? {
        CappedRead::Held(held) => Ok(Some(held)),
        CappedRead::Missing | CappedRead::TooLarge => Ok(None),
    }
}

/// Fails unless `path` holds exactly `bytes` with `owner`.
fn expect_held(
    client: &orbit_incus::Local,
    path: orbit_incus::FilePath<'_>,
    bytes: &[u8],
    owner: orbit_incus::FileOwner,
    deadline: Instant,
) -> Result<(), String> {
    expect_held_labeled(
        client,
        path,
        bytes,
        owner,
        "Codex user configuration",
        deadline,
    )
}

fn expect_held_labeled(
    client: &orbit_incus::Local,
    path: orbit_incus::FilePath<'_>,
    bytes: &[u8],
    owner: orbit_incus::FileOwner,
    label: &str,
    deadline: Instant,
) -> Result<(), String> {
    let wanted = Held {
        bytes: bytes.to_vec(),
        owner,
    };
    if read_capped(client, path, bytes.len(), deadline)? == Some(wanted) {
        Ok(())
    } else {
        Err(format!("file.ensure_failed: {label} read-back"))
    }
}

const AGENT_HOME: &str = "/home/agent";
const AGENT_DIR: orbit_incus::FileOwner = orbit_incus::FileOwner {
    uid: super::AGENT_UID,
    gid: super::AGENT_UID,
    mode: 0o755,
};
const AGENT_PRIVATE_DIR: orbit_incus::FileOwner = orbit_incus::FileOwner {
    uid: super::AGENT_UID,
    gid: super::AGENT_UID,
    mode: 0o700,
};
const AGENT_PRIVATE_FILE: orbit_incus::FileOwner = orbit_incus::FileOwner {
    uid: super::AGENT_UID,
    gid: super::AGENT_UID,
    mode: 0o600,
};
const CONN_SETTINGS_MAX: usize = 1024 * 1024;
const CONN_SECRET_MAX: usize = 4096;

/// Verifies `folder` is a real directory (never a symlink). When `create` is true, creates a missing directory owned by
/// `owner` and verifies its read-back metadata. Answers whether the directory is ready to traverse.
fn ensure_agent_dir(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    folder: &str,
    owner: orbit_incus::FileOwner,
    create: bool,
    deadline: Instant,
) -> Result<bool, String> {
    let path = orbit_incus::FilePath::new(project, name, folder).map_err(incus::incus_error)?;
    match client
        .stat_file(path, deadline)
        .map_err(incus::incus_error)?
    {
        Some(info) if info.kind == orbit_incus::FileKind::Directory => Ok(true),
        Some(_) => {
            tracing::warn!(
                instance = name,
                path = folder,
                "leaving Conn provider configuration untouched: expected directory"
            );
            Ok(false)
        }
        None if !create => Ok(false),
        None => {
            client
                .make_dir(path, owner, deadline)
                .map_err(incus::incus_error)?;
            let info = client
                .stat_file(path, deadline)
                .map_err(incus::incus_error)?;
            if !info.is_some_and(|info| {
                info.kind == orbit_incus::FileKind::Directory && info.owner == owner
            }) {
                return Err(format!("file.ensure_failed: {folder} read-back"));
            }
            Ok(true)
        }
    }
}

/// Reconciles Conn Server's per-Instance `userdata/settings.json` and protected Antigravity secret file so Grok and
/// Antigravity are enabled beside Claude Code and Codex without touching unrelated user settings or global Conn
/// defaults. Never follows symlinks, never writes credentials into `settings.json`, and returns whether either file
/// changed (requiring a running Conn Server to restart so it reloads settings and secrets).
fn sync_conn_provider_config(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    token: Option<&str>,
    deadline: Instant,
) -> Result<bool, String> {
    let (Some(userdata_dir), Some(settings_path), Some(secrets_dir), Some(secret_path)) = (
        orbit_ai_forwarder::conn_userdata_dir(name),
        orbit_ai_forwarder::conn_settings_path(name),
        orbit_ai_forwarder::conn_secrets_dir(name),
        orbit_ai_forwarder::conn_antigravity_secret_path(name),
    ) else {
        return Ok(false);
    };
    let conn_dir = super::conn::STATE_PARENT;
    let instance_dir = format!("{conn_dir}/{name}");

    if !ensure_agent_dir(
        client, project, name, AGENT_HOME, AGENT_DIR, false, deadline,
    )? {
        return Ok(false);
    }

    let Some(token) = token else {
        for dir in [conn_dir, &instance_dir, &userdata_dir, &secrets_dir] {
            if !ensure_agent_dir(client, project, name, dir, AGENT_DIR, false, deadline)? {
                return Ok(false);
            }
        }
        let secret_file =
            orbit_incus::FilePath::new(project, name, &secret_path).map_err(incus::incus_error)?;
        let Some(info) = client
            .stat_file(secret_file, deadline)
            .map_err(incus::incus_error)?
        else {
            return Ok(false);
        };
        if info.kind != orbit_incus::FileKind::File {
            tracing::warn!(
                instance = name,
                path = secret_path,
                "leaving Conn Antigravity secret untouched: not a regular file"
            );
            return Ok(false);
        }
        // Larger than any Orbit credential: a personal key, left to its owner.
        let Some(held) = read_capped(
            client,
            secret_file,
            orbit_ai_forwarder::CREDENTIAL_MAX_LEN,
            deadline,
        )?
        else {
            return Ok(false);
        };
        // Any Orbit-managed credential goes: this Instance's own, and one a copy carried from another Instance.
        if !orbit_ai_forwarder::is_orbit_placeholder(&held.bytes) {
            return Ok(false);
        }
        return client
            .delete_file(secret_file, deadline)
            .map_err(incus::incus_error);
    };

    for (dir, owner) in [
        (conn_dir, AGENT_DIR),
        (&instance_dir, AGENT_DIR),
        (&userdata_dir, AGENT_DIR),
        (&secrets_dir, AGENT_PRIVATE_DIR),
    ] {
        if !ensure_agent_dir(client, project, name, dir, owner, true, deadline)? {
            return Ok(false);
        }
    }

    let mut changed = false;
    let mut effective_settings: Option<String> = None;

    let settings_file =
        orbit_incus::FilePath::new(project, name, &settings_path).map_err(incus::incus_error)?;
    match client
        .stat_file(settings_file, deadline)
        .map_err(incus::incus_error)?
    {
        None => {
            if let orbit_ai_forwarder::ConnSettingsUpdate::Updated(rendered) =
                orbit_ai_forwarder::reconcile_conn_settings(None)
            {
                client
                    .publish_file(
                        settings_file,
                        AGENT_PRIVATE_FILE,
                        rendered.as_bytes(),
                        deadline,
                    )
                    .map_err(incus::incus_error)?;
                expect_held_labeled(
                    client,
                    settings_file,
                    rendered.as_bytes(),
                    AGENT_PRIVATE_FILE,
                    "Conn settings",
                    deadline,
                )?;
                effective_settings = Some(rendered);
                changed = true;
            }
        }
        Some(info) if info.kind == orbit_incus::FileKind::File => {
            if let Some(held) = read_capped(client, settings_file, CONN_SETTINGS_MAX, deadline)? {
                match std::str::from_utf8(&held.bytes).ok().map(|raw| {
                    (
                        raw.to_owned(),
                        orbit_ai_forwarder::reconcile_conn_settings(Some(raw)),
                    )
                }) {
                    Some((_, orbit_ai_forwarder::ConnSettingsUpdate::Updated(rendered))) => {
                        client
                            .publish_file(
                                settings_file,
                                AGENT_PRIVATE_FILE,
                                rendered.as_bytes(),
                                deadline,
                            )
                            .map_err(incus::incus_error)?;
                        expect_held_labeled(
                            client,
                            settings_file,
                            rendered.as_bytes(),
                            AGENT_PRIVATE_FILE,
                            "Conn settings",
                            deadline,
                        )?;
                        effective_settings = Some(rendered);
                        changed = true;
                    }
                    Some((raw, orbit_ai_forwarder::ConnSettingsUpdate::Unchanged)) => {
                        effective_settings = Some(raw);
                    }
                    Some((_, orbit_ai_forwarder::ConnSettingsUpdate::Invalid))
                    | Some((_, _))
                    | None => {
                        tracing::warn!(
                            instance = name,
                            path = settings_path,
                            "leaving unreadable Conn settings.json untouched"
                        );
                    }
                }
            } else {
                tracing::warn!(
                    instance = name,
                    path = settings_path,
                    "leaving oversized Conn settings.json untouched"
                );
            }
        }
        Some(_) => {
            tracing::warn!(
                instance = name,
                path = settings_path,
                "leaving Conn settings.json untouched: not a regular file"
            );
        }
    }

    // Only manage the Antigravity secret file when `settings.json` uses Orbit's default `gemini-api-key`
    // secret-store slot; preserve explicit opt-outs, custom auth methods, and personal user API keys.
    if !effective_settings
        .as_deref()
        .is_some_and(orbit_ai_forwarder::conn_antigravity_uses_managed_key)
    {
        return Ok(changed);
    }

    let secret_file =
        orbit_incus::FilePath::new(project, name, &secret_path).map_err(incus::incus_error)?;
    let secret_bytes = token.as_bytes();
    match client
        .stat_file(secret_file, deadline)
        .map_err(incus::incus_error)?
    {
        None => {
            client
                .publish_file(secret_file, AGENT_PRIVATE_FILE, secret_bytes, deadline)
                .map_err(incus::incus_error)?;
            expect_held_labeled(
                client,
                secret_file,
                secret_bytes,
                AGENT_PRIVATE_FILE,
                "Conn Antigravity secret",
                deadline,
            )?;
            changed = true;
        }
        Some(info) if info.kind == orbit_incus::FileKind::File => {
            let Some(held) = read_capped(
                client,
                secret_file,
                orbit_ai_forwarder::CREDENTIAL_MAX_LEN,
                deadline,
            )?
            else {
                // Larger than any Hub-issued credential or seed placeholder: a personal key, left untouched.
                return Ok(changed);
            };
            if held.owner == AGENT_PRIVATE_FILE && held.bytes == secret_bytes {
                // Already converged on the Instance's current Hub-issued credential.
            } else if held.bytes.is_empty() || orbit_ai_forwarder::is_orbit_placeholder(&held.bytes)
            {
                client
                    .publish_file(secret_file, AGENT_PRIVATE_FILE, secret_bytes, deadline)
                    .map_err(incus::incus_error)?;
                expect_held_labeled(
                    client,
                    secret_file,
                    secret_bytes,
                    AGENT_PRIVATE_FILE,
                    "Conn Antigravity secret",
                    deadline,
                )?;
                changed = true;
            }
        }
        Some(_) => {
            tracing::warn!(
                instance = name,
                path = secret_path,
                "leaving Conn Antigravity secret untouched: not a regular file"
            );
        }
    }

    Ok(changed)
}

const MODEL_ENV_MAX: usize = 64 * 1024;
const SNAPSHOT_ROLLBACK_MIN_BUDGET: Duration = Duration::from_secs(30);
const SNAPSHOT_RESTORE_PER_FILE_MIN_BUDGET: Duration = Duration::from_secs(15);

/// A credential file removed from a default Instance before taking a seed snapshot and restored afterward.
pub(super) struct SnapshotSecret {
    path: String,
    bytes: Zeroizing<Vec<u8>>,
    owner: orbit_incus::FileOwner,
}

impl std::fmt::Debug for SnapshotSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotSecret")
            .field("path", &self.path)
            .field("bytes_len", &self.bytes.len())
            .field("owner", &self.owner)
            .finish()
    }
}

struct SnapshotSecretPlan {
    restorable: Vec<SnapshotSecret>,
    remove_legacy_env: bool,
}

/// Preflight-reads and validates every per-Instance credential path without modifying the container.
/// Fails closed on any unreadable, non-regular, symlinked, or oversized credential file so a seed snapshot never
/// leaks credentials and no file is deleted before preflight succeeds.
fn plan_snapshot_secrets(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    deadline: Instant,
) -> Result<SnapshotSecretPlan, String> {
    let mut restorable = Vec::new();

    let env_path = orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::MODEL_ENV)
        .map_err(incus::incus_error)?;
    match client
        .stat_file(env_path, deadline)
        .map_err(incus::incus_error)?
    {
        None => {}
        Some(info) if info.kind == orbit_incus::FileKind::File => {
            match read_capped_checked(client, env_path, MODEL_ENV_MAX, deadline)? {
                CappedRead::Missing => {}
                CappedRead::TooLarge => {
                    return Err(format!(
                        "snapshot.secret_too_large: {} exceeds {MODEL_ENV_MAX} bytes",
                        orbit_ai_forwarder::MODEL_ENV
                    ));
                }
                CappedRead::Held(held) => restorable.push(SnapshotSecret {
                    path: orbit_ai_forwarder::MODEL_ENV.into(),
                    bytes: Zeroizing::new(held.bytes),
                    owner: held.owner,
                }),
            }
        }
        Some(_) => {
            return Err(format!(
                "snapshot.secret_not_regular: {} is not a regular file",
                orbit_ai_forwarder::MODEL_ENV
            ));
        }
    }

    if let (Some(userdata_dir), Some(secrets_dir), Some(secret_path)) = (
        orbit_ai_forwarder::conn_userdata_dir(name),
        orbit_ai_forwarder::conn_secrets_dir(name),
        orbit_ai_forwarder::conn_antigravity_secret_path(name),
    ) {
        let conn_dir = super::conn::STATE_PARENT;
        let instance_dir = format!("{conn_dir}/{name}");
        let mut dirs_present = true;
        for dir in [
            AGENT_HOME,
            conn_dir,
            &instance_dir,
            &userdata_dir,
            &secrets_dir,
        ] {
            let dir_path =
                orbit_incus::FilePath::new(project, name, dir).map_err(incus::incus_error)?;
            match client
                .stat_file(dir_path, deadline)
                .map_err(incus::incus_error)?
            {
                Some(info) if info.kind == orbit_incus::FileKind::Directory => {}
                None => {
                    dirs_present = false;
                    break;
                }
                Some(_) => {
                    return Err(format!(
                        "snapshot.secret_path_unsafe: {dir} is not a directory"
                    ));
                }
            }
        }
        if dirs_present {
            let secret_file = orbit_incus::FilePath::new(project, name, &secret_path)
                .map_err(incus::incus_error)?;
            match client
                .stat_file(secret_file, deadline)
                .map_err(incus::incus_error)?
            {
                None => {}
                Some(info) if info.kind == orbit_incus::FileKind::File => {
                    match read_capped_checked(client, secret_file, CONN_SECRET_MAX, deadline)? {
                        CappedRead::Missing => {}
                        CappedRead::TooLarge => {
                            return Err(format!(
                                "snapshot.secret_too_large: {secret_path} exceeds {CONN_SECRET_MAX} bytes"
                            ));
                        }
                        CappedRead::Held(held) => restorable.push(SnapshotSecret {
                            path: secret_path,
                            bytes: Zeroizing::new(held.bytes),
                            owner: held.owner,
                        }),
                    }
                }
                Some(_) => {
                    return Err(format!(
                        "snapshot.secret_not_regular: {secret_path} is not a regular file"
                    ));
                }
            }
        }
    }

    let legacy = orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::LEGACY_MODEL_ENV)
        .map_err(incus::incus_error)?;
    let remove_legacy_env = matches!(
        client
            .stat_file(legacy, deadline)
            .map_err(incus::incus_error)?,
        Some(info) if info.kind == orbit_incus::FileKind::File
    );

    Ok(SnapshotSecretPlan {
        restorable,
        remove_legacy_env,
    })
}

fn rollback_removed_secrets(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    removed: &[SnapshotSecret],
    primary_error: String,
    deadline: Instant,
) -> String {
    if removed.is_empty() {
        return primary_error;
    }
    let restore_deadline = deadline.max(Instant::now() + SNAPSHOT_ROLLBACK_MIN_BUDGET);
    match restore_snapshot_secrets(client, project, name, removed, restore_deadline) {
        Ok(()) => primary_error,
        Err(restore_error) => format!(
            "{primary_error}; restoring removed snapshot credentials failed: {restore_error}"
        ),
    }
}

fn delete_planned_secrets(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    planned: Vec<SnapshotSecret>,
    deadline: Instant,
) -> Result<Vec<SnapshotSecret>, String> {
    let mut removed = Vec::with_capacity(planned.len());
    for secret in planned {
        let path = match orbit_incus::FilePath::new(project, name, &secret.path) {
            Ok(path) => path,
            Err(error) => {
                return Err(rollback_removed_secrets(
                    client,
                    project,
                    name,
                    &removed,
                    incus::incus_error(error),
                    deadline,
                ));
            }
        };
        match client.delete_file(path, deadline) {
            Ok(true) => removed.push(secret),
            Ok(false) => {}
            Err(error) => {
                let delete_error = incus::incus_error(error);
                let check_deadline =
                    deadline.max(Instant::now() + SNAPSHOT_RESTORE_PER_FILE_MIN_BUDGET);
                // A timed-out or interrupted DELETE may still have unlinked the file on Incus;
                // include it in rollback unless a read-back stat confirms it is still present.
                let still_present = matches!(
                    client.stat_file(path, check_deadline),
                    Ok(Some(info)) if info.kind == orbit_incus::FileKind::File
                );
                if !still_present {
                    removed.push(secret);
                }
                return Err(rollback_removed_secrets(
                    client,
                    project,
                    name,
                    &removed,
                    delete_error,
                    deadline,
                ));
            }
        }
    }
    Ok(removed)
}

/// Pulls and removes every per-Instance model credential file (`MODEL_ENV`, the Conn Antigravity secret file, and any
/// legacy `/home/agent/.orbit-model.env`) so a seed snapshot never captures a default Instance's credential.
///
/// Performs read-only preflight across every target before deleting anything, deletes the disposable legacy env file
/// before restorable secrets, and restores every already-removed secret if a later removal fails.
pub(super) fn pull_and_delete_snapshot_secrets(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    deadline: Instant,
) -> Result<Vec<SnapshotSecret>, String> {
    let plan = plan_snapshot_secrets(client, project, name, deadline)?;
    if plan.remove_legacy_env {
        let legacy =
            orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::LEGACY_MODEL_ENV)
                .map_err(incus::incus_error)?;
        client
            .delete_file(legacy, deadline)
            .map_err(incus::incus_error)?;
    }
    delete_planned_secrets(client, project, name, plan.restorable, deadline)
}

fn restore_one_snapshot_secret(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    secret: &SnapshotSecret,
    deadline: Instant,
) -> Result<(), String> {
    let path =
        orbit_incus::FilePath::new(project, name, &secret.path).map_err(incus::incus_error)?;
    client
        .publish_file(path, secret.owner, &secret.bytes, deadline)
        .map_err(incus::incus_error)?;
    expect_held_labeled(
        client,
        path,
        &secret.bytes,
        secret.owner,
        "snapshot credential",
        deadline,
    )
}

/// Restores the per-Instance model credential files removed by [`pull_and_delete_snapshot_secrets`] with their exact
/// original ownership and mode. Attempts every file even if an earlier restore fails and returns a safe error listing
/// any failed paths without secret contents.
pub(super) fn restore_snapshot_secrets(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    saved: &[SnapshotSecret],
    deadline: Instant,
) -> Result<(), String> {
    let mut failures = Vec::new();
    for secret in saved {
        let file_deadline = deadline.max(Instant::now() + SNAPSHOT_RESTORE_PER_FILE_MIN_BUDGET);
        if let Err(error) =
            restore_one_snapshot_secret(client, project, name, secret, file_deadline)
        {
            failures.push(format!("{}: {error}", secret.path));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("snapshot.restore_failed: {}", failures.join("; ")))
    }
}

/// A buffer that keeps at most `limit` bytes and notes whether there were more, so a larger file is left alone.
struct Capped {
    bytes: Vec<u8>,
    limit: usize,
    over: bool,
}

impl std::io::Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.over || buf.len() > self.limit.saturating_sub(self.bytes.len()) {
            self.over = true;
            self.bytes.clear();
        } else {
            self.bytes.extend_from_slice(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Reconcile the services door and, independently, model providers. Only a change to Conn's
/// environment, settings or managed secret needs a restart. Codex reads its config at launch.
fn sync_model_files(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    gateway: Ipv4Addr,
    provision: &Provision,
    models_enabled: bool,
) -> Result<bool, String> {
    let (files, model_token) = match provision {
        Provision::Credential(token) if models_enabled => (
            orbit_ai_forwarder::model_files(Some((gateway, token))),
            Some(token.as_str()),
        ),
        Provision::Credential(token) => {
            (orbit_ai_forwarder::annotation_files(gateway, token), None)
        }
        Provision::Unknown if !holds_foreign_credential(client, project, name)? => {
            tracing::warn!(
                instance = name,
                "the Hub did not answer for the Instance's AI Router credential; its model files stay as they are"
            );
            return Ok(false);
        }
        Provision::Withdrawn | Provision::Unknown => (orbit_ai_forwarder::model_files(None), None),
    };
    let mut changed = false;
    let mut config_changed = false;
    for (path, contents) in files {
        let file_changed = if let Some(contents) = contents {
            let mode = if path == orbit_ai_forwarder::MODEL_ENV {
                "0600"
            } else {
                "0644"
            };
            incus::push_file_changed_with(
                client,
                project,
                name,
                path,
                0,
                0,
                mode,
                contents.as_bytes(),
            )?
        } else {
            let path =
                orbit_incus::FilePath::new(project, name, path).map_err(incus::incus_error)?;
            client
                .delete_file(path, Instant::now() + Duration::from_secs(30))
                .map_err(incus::incus_error)?
        };
        // Codex reads its own config at launch, so this invalidates discovery without a restart.
        if path == orbit_ai_forwarder::CODEX_CONFIG {
            config_changed |= file_changed;
        } else {
            changed |= file_changed;
        }
    }
    changed |= sync_conn_provider_config(
        client,
        project,
        name,
        model_token,
        Instant::now() + Duration::from_secs(30),
    )?;
    let migrated = remove_obsolete_codex_provider(
        client,
        project,
        name,
        Instant::now() + Duration::from_secs(30),
    )?;
    changed |= remove_legacy_model_env(
        client,
        project,
        name,
        Instant::now() + Duration::from_secs(30),
    )?;
    if config_changed || migrated || changed {
        super::conn::invalidate_providers(project, name);
    }
    Ok(changed)
}

/// How long a lifecycle step waits for the Hub's answer about an Instance's credential.
const CREDENTIAL_LIMIT: Duration = Duration::from_secs(10);

/// The Hub's record of per-Instance AI Router credentials, as a node asks it.
pub(super) trait CredentialSource {
    /// The Instance's current credential. The Hub issues one on the first fetch and never reissues a revoked Instance.
    fn fetch(&self, instance_id: i64) -> orbit_ai_forwarder::CredentialDecision;
}

/// The Hub over the agent's own NATS connection.
struct Hub<'a>(&'a Context);

impl CredentialSource for Hub<'_> {
    fn fetch(&self, instance_id: i64) -> orbit_ai_forwarder::CredentialDecision {
        let Some(nats) = self.0.nats.as_ref() else {
            return orbit_ai_forwarder::CredentialDecision::Unavailable;
        };
        let hub = orbit_ai_forwarder::CredentialClient::new(
            nats.client.clone(),
            &self.0.subject_prefix,
            &self.0.node,
        );
        nats.runtime.block_on(async {
            tokio::time::timeout(CREDENTIAL_LIMIT, hub.fetch(instance_id))
                .await
                .unwrap_or(orbit_ai_forwarder::CredentialDecision::Unavailable)
        })
    }
}

/// What a container's model files should hold, as the Hub answered. Debug output never shows the credential.
#[derive(PartialEq, Eq)]
pub(super) enum Provision {
    /// The Instance's own Hub-issued credential.
    Credential(Zeroizing<String>),
    /// No credential: the Hub revoked or refuses the Instance. Orbit-managed credentials go.
    Withdrawn,
    /// The Hub could not answer. The container keeps its own credential, and loses any other Instance's.
    Unknown,
}

impl std::fmt::Debug for Provision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Credential(_) => "Credential(..)",
            Self::Withdrawn => "Withdrawn",
            Self::Unknown => "Unknown",
        })
    }
}

/// What container `name` should hold. Only the Hub decides: nothing is derived from the node's NATS seed, so a seed
/// rotation neither issues, changes nor restores a credential, and a revoked Instance stays without one on every wake,
/// reconciliation and restart until the Hub reissues it. Each Instance fetches its own, so a copy never keeps its
/// source's.
pub(super) fn provision(hub: &dyn CredentialSource, name: &str) -> Provision {
    use orbit_ai_forwarder::CredentialDecision;

    let Some(id) = name
        .strip_prefix("instance-")
        .and_then(|id| id.parse::<i64>().ok())
        .filter(|id| *id > 0 && name == format!("instance-{id}"))
    else {
        return Provision::Withdrawn;
    };
    match hub.fetch(id) {
        CredentialDecision::Issued {
            instance_id,
            credential,
            ..
        } if instance_id == id
            && orbit_ai_forwarder::is_placeholder_for(credential.expose().as_bytes(), name) =>
        {
            Provision::Credential(Zeroizing::new(credential.expose().to_owned()))
        }
        CredentialDecision::Revoked | CredentialDecision::InstanceDenied => Provision::Withdrawn,
        _ => Provision::Unknown,
    }
}

pub(super) fn sync_model_env(ctx: &Context, project: &str, name: &str) -> Result<bool, String> {
    let s = ctx.roles.effective();
    if !super::super::role::installed_roles(&s.role_marks())
        .iter()
        .any(|role| role == "app-dev")
    {
        return Ok(false);
    }
    let gateway: Ipv4Addr = bridge_gateway(&ctx.roles)?
        .parse()
        .map_err(|_| "the Instance bridge must be IPv4")?;
    sync_model_files(
        &orbit_incus::Local::default(),
        project,
        name,
        gateway,
        &provision(&Hub(ctx), name),
        super::super::roles::ai_forwarder::enabled(&s),
    )
    // A partial write may precede the failure.
    .inspect_err(|_| super::conn::invalidate_providers(project, name))
}

/// Whether the container's model environment holds a credential that is not its own, as a copy of another Instance
/// would.
fn holds_foreign_credential(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
) -> Result<bool, String> {
    let path = orbit_incus::FilePath::new(project, name, orbit_ai_forwarder::MODEL_ENV)
        .map_err(incus::incus_error)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let Some(held) = read_capped(client, path, MODEL_ENV_MAX, deadline)? else {
        return Ok(false);
    };
    let held = Zeroizing::new(held.bytes);
    Ok(held
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            line.strip_prefix(b"ROUTER_TOKEN=")
                .or_else(|| line.strip_prefix(b"ORBIT_MODEL_KEY="))
        })
        .any(|token| !orbit_ai_forwarder::is_placeholder_for(token, name)))
}

pub(super) fn sync_running_model_env(
    ctx: &Context,
    project: &str,
    name: &str,
) -> Result<(), String> {
    let restarted = sync_running_model_env_changed(ctx, project, name)?;
    if !restarted
        && let Some(id) = name
            .strip_prefix("instance-")
            .and_then(|id| id.parse::<u64>().ok())
    {
        refresh_providers(ctx, project, name, id, None);
    }
    Ok(())
}

pub(super) fn refresh_providers(
    ctx: &Context,
    project: &str,
    name: &str,
    id: u64,
    identity: Option<super::conn::RunningConnIdentity>,
) {
    let s = ctx.roles.effective();
    let available = super::super::roles::runtime::installed_agent_drivers(&s);
    if let Err(error) = super::conn::refresh_providers_with_identity(
        &s, project, name, id, &available, false, identity,
    ) {
        tracing::warn!(instance = id, %error, "Conn provider discovery refresh failed during model sync");
    }
}

/// Syncs model forwarding files on a running Instance and restarts `conn-server.service` only when its environment,
/// settings, or managed secret changed. Answers whether `conn-server.service` was restarted.
pub(super) fn sync_running_model_env_changed(
    ctx: &Context,
    project: &str,
    name: &str,
) -> Result<bool, String> {
    let changed = sync_model_env(ctx, project, name)?;
    restart_conn_if_changed(
        &orbit_incus::Local::default(),
        project,
        name,
        changed,
        || {
            super::wait_systemd(project, name)?;
            incus::exec(project, name, 30, &["systemctl", "daemon-reload"])?;
            incus::exec(
                project,
                name,
                65,
                &["systemctl", "try-restart", super::conn::UNIT],
            )?;
            Ok(())
        },
    )
}

fn restart_conn_if_changed(
    client: &orbit_incus::Local,
    project: &str,
    name: &str,
    changed: bool,
    restart: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    if !changed {
        return Ok(false);
    }
    let unit = orbit_incus::FilePath::new(project, name, super::conn::UNIT_PATH)
        .map_err(incus::incus_error)?;
    if client
        .stat_file(unit, Instant::now() + Duration::from_secs(30))
        .map_err(incus::incus_error)?
        .is_none()
    {
        return Ok(false);
    }
    restart()?;
    Ok(true)
}

/// One file to write, and whether it is written only over an Orbit-managed file already there (the mail proxies exist
/// only once the mail path was set up).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub content: String,
    pub only_over: Option<&'static str>,
}

/// Every node-bound file of a container that runs `selection` on the node whose bridge gateway is `gateway` and whose
/// development mail goes to `smtp`; without a target the mail proxies keep the one they have. `web` is the Instance's web
/// server, when it serves web pages. `pkg_cache` controls whether shared package cache variables are emitted (true only
/// on idmapped-capable development hosts), and `toolset` the development variables.
pub fn files(
    s: &Settings,
    rt: &instances::Runtime,
    gateway: &str,
    smtp: Option<MailTarget>,
    web: Option<&Web>,
    pkg_cache: bool,
    toolset: instances::Toolset,
) -> Result<Vec<File>, String> {
    let mut files: Vec<File> =
        instances::node_bound_files(s, rt, &egress::origin(gateway), pkg_cache, toolset)
            .into_iter()
            .map(|(path, content)| File {
                path,
                content,
                only_over: None,
            })
            .collect();
    if let Some(web) = web {
        let names = Names {
            prefix: &s.prefix,
            path: "",
            php_bin: "",
        };
        files.push(File {
            path: names.web_config(),
            content: render::web_config(web, gateway, render::Mode::Development)?,
            only_over: None,
        });
    }
    // The mail sockets listen inside the container; only their services name the Mailpit.
    files.extend(
        smtp.into_iter()
            .flat_map(|smtp| mail::units(&s.prefix, smtp))
            .filter(|(unit, _)| unit.ends_with(".service"))
            .map(|(unit, content)| File {
                path: format!("/etc/systemd/system/{unit}"),
                content,
                only_over: Some(mail::MARKER),
            }),
    );
    Ok(files)
}

const LEGACY_RUNTIME_MARKER: &str = "# Managed by Orbit.";

fn stale_runtime_files(prefix: &str) -> &'static [&'static str] {
    if prefix == "orbit" {
        &[]
    } else {
        // Legacy `90-orbit-runtime.*` sorts after `90-<prefix>-runtime.*` (e.g. `90-orbit-alt-runtime.*`) and overwrites
        // PATH and proxy settings.
        &[
            "/etc/systemd/system.conf.d/90-orbit-runtime.conf",
            "/etc/profile.d/90-orbit-runtime.sh",
        ]
    }
}

/// The development variables this node gives its development containers.
fn toolset(s: &Settings) -> instances::Toolset {
    let root = super::super::roles::runtime::root(s);
    instances::Toolset::of(&root, super::FLAVOR)
}

/// Brings running container `name`'s runtime environment and apt proxy ([`instances::node_bound_files`]) up to this
/// node's, as `node.converge` does for every running development container. A wake that resumes a frozen container
/// runs it: the converge skipped that container, so its files may predate the node's runtime folder (such as
/// `ORBIT_TEST_NATS_SERVER`). Restarts nothing. Answers whether a file changed.
pub(super) fn refresh_running_runtime_env(
    ctx: &Context,
    project: &str,
    name: &str,
) -> Result<bool, String> {
    let s = ctx.roles.effective();
    let gateway = bridge_gateway(&s)?;
    let pkg_cache = super::dev_pkg_cache(&s, &orbit_incus::Local::default(), project)?;
    let rt = super::runtime(project, name)?;
    let files =
        instances::node_bound_files(&s, &rt, &egress::origin(&gateway), pkg_cache, toolset(&s));
    instances::push_runtime_env(project, name, files, true)
}

/// Writes this node's [`files`] into container `name`.
pub fn rewrite(ctx: &Context, project: &str, name: &str, web: Option<&Web>) -> Result<(), String> {
    let s = ctx.roles.effective();
    super::github::rebind(&s.prefix, project, name)?;
    let gateway = bridge_gateway(&s)?;
    sync_model_env(ctx, project, name)?;
    let client = orbit_incus::Local::default();
    for stale in stale_runtime_files(&s.prefix) {
        let managed = incus::pull_file(project, name, stale)?
            .is_some_and(|(bytes, _)| bytes.starts_with(LEGACY_RUNTIME_MARKER.as_bytes()));
        if managed {
            let path =
                orbit_incus::FilePath::new(project, name, stale).map_err(incus::incus_error)?;
            client
                .delete_file(
                    path,
                    std::time::Instant::now() + std::time::Duration::from_secs(30),
                )
                .map_err(incus::incus_error)?;
        }
    }
    let pkg_cache = super::dev_pkg_cache(&s, &client, project)?;
    let rt = super::runtime(project, name)?;
    // This node's target for the container, never one it brought from another node. A container without proxies gets
    // them once it runs ([`super::mail_target::after_wake`]).
    let smtp = mailpit::Files::of(&s).target_for(mail::installed(project, name, &s.prefix)?);
    for file in files(&s, &rt, &gateway, smtp, web, pkg_cache, toolset(&s))? {
        if let Some(marker) = file.only_over {
            let managed = incus::pull_file(project, name, &file.path)?
                .is_some_and(|(bytes, _)| bytes.starts_with(marker.as_bytes()));
            if !managed {
                continue;
            }
        }
        incus::push_file(
            project,
            name,
            &file.path,
            0,
            0,
            "0644",
            file.content.as_bytes(),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::{mailpit::tests::target, tests::settings};

    /// A container made on node A, whose bridge gateway is 10.10.0.1 and which ran its own Mailpit there, is rewritten
    /// for node B (10.20.0.1), whose mail goes to the fleet's: every node-bound file names B or the fleet's Mailpit, and
    /// none still names A.
    #[test]
    fn every_node_bound_file_names_the_destination() {
        const CACHED: instances::Toolset = instances::Toolset::Development { sccache: true };
        let s = settings("orbit-alt");
        let web = Web {
            root: Some("/srv/workspace/public".into()),
            application: "/srv/workspace".into(),
            serve: crate::executor::instance::render::Serve::Php,
        };
        let fleet = target("10.44.0.17", 1025);
        let sel = instances::Runtime::Legacy;
        let a = files(
            &s,
            &sel,
            "10.10.0.1",
            Some(target("10.10.0.1", 1025)),
            Some(&web),
            true,
            CACHED,
        )
        .unwrap();
        let b = files(&s, &sel, "10.20.0.1", Some(fleet), Some(&web), true, CACHED).unwrap();
        let paths = |f: &[File]| f.iter().map(|f| f.path.clone()).collect::<Vec<_>>();
        assert_eq!(paths(&a), paths(&b));
        for want in [
            "/etc/systemd/system.conf.d/90-orbit-alt-runtime.conf",
            "/etc/profile.d/90-orbit-alt-runtime.sh",
            "/etc/apt/apt.conf.d/90orbit-alt-egress",
            "/etc/orbit-alt/frankenphp.Caddyfile",
        ] {
            assert!(paths(&b).iter().any(|p| p == want), "{want}");
        }
        assert!(
            b.iter()
                .any(|f| f.path.ends_with(".service") && f.only_over == Some(mail::MARKER))
        );
        for (old, new) in a.iter().zip(&b) {
            assert!(
                old.content.contains("10.10.0.1"),
                "{} names the gateway",
                old.path
            );
            assert!(
                !new.content.contains("10.10.0.1"),
                "{} still names node A",
                new.path
            );
            let names = if new.only_over.is_some() {
                "ExecStart=/usr/lib/systemd/systemd-socket-proxyd 10.44.0.17:1025\n"
            } else {
                "10.20.0.1"
            };
            assert!(new.content.contains(names), "{} names {names}", new.path);
        }
        let runtime_conf = &b
            .iter()
            .find(|f| f.path.ends_with("90-orbit-alt-runtime.conf"))
            .unwrap()
            .content;
        assert!(
            runtime_conf.contains("NO_PROXY=localhost,127.0.0.1,::1,10.20.0.1,.orbit,.test,.prod"),
            "{runtime_conf}"
        );
        assert!(
            runtime_conf.contains("no_proxy=localhost,127.0.0.1,::1,10.20.0.1,.orbit,.test,.prod"),
            "{runtime_conf}"
        );
        let caddy = &b
            .iter()
            .find(|f| f.path.ends_with("Caddyfile"))
            .unwrap()
            .content;
        assert!(caddy.contains("trusted_proxies static 10.20.0.1/32"));
        assert!(caddy.contains("remote_ip 10.20.0.1/32"));
        // Without a target the proxies keep the one they have: nothing is written over them.
        assert!(
            files(&s, &sel, "10.20.0.1", None, Some(&web), true, CACHED)
                .unwrap()
                .iter()
                .all(|f| f.only_over.is_none())
        );
        // An Instance without web pages has no FrankenPHP configuration to write.
        assert!(
            !paths(&files(&s, &sel, "10.20.0.1", Some(fleet), None, true, CACHED).unwrap())
                .iter()
                .any(|p| p.ends_with("Caddyfile"))
        );
        // Nested / non-idmapped nodes emit no package cache env vars in runtime files.
        let nested = files(&s, &sel, "10.20.0.1", Some(fleet), None, false, CACHED).unwrap();
        // The runtime environment names the container's own minors.
        let bun = instances::Runtime::Selected(instances::Selection {
            php: None,
            bun: Some("1.4".into()),
        });
        let shell = files(&s, &bun, "10.20.0.1", Some(fleet), None, false, CACHED)
            .unwrap()
            .into_iter()
            .find(|f| f.path.ends_with("90-orbit-alt-runtime.sh"))
            .unwrap()
            .content;
        assert!(
            shell.contains(
                "PATH=/opt/orbit-alt-runtime/bun/1.4/bin:/opt/orbit-alt-runtime/bin${_orbit_path:+:$_orbit_path}\n"
            ),
            "{shell}"
        );
        for f in &nested {
            assert!(
                !f.content.contains(instances::PKG_CACHE_MOUNT),
                "{} must not reference pkg cache on nested node",
                f.path
            );
        }
    }

    #[test]
    fn non_default_prefix_clears_legacy_orbit_runtime_drop_ins() {
        assert_eq!(
            stale_runtime_files("orbit-alt"),
            &[
                "/etc/systemd/system.conf.d/90-orbit-runtime.conf",
                "/etc/profile.d/90-orbit-runtime.sh",
            ]
        );
        assert!(stale_runtime_files("orbit").is_empty());
    }

    const DIR: &[u8] = b"HTTP/1.0 200 OK\r\nX-Incus-type: directory\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0755\r\nContent-Length: 0\r\n\r\n";
    const OK: &[u8] = b"HTTP/1.0 200 OK\r\nContent-Length: 0\r\n\r\n";
    const MISSING: &[u8] = b"HTTP/1.0 404 Not Found\r\nContent-Length: 0\r\n\r\n";
    const CONN_PARENTS: &[&str] = &[
        "%2Fetc",
        "%2Fetc%2Fsystemd",
        "%2Fetc%2Fsystemd%2Fsystem",
        "%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service.d",
    ];
    const CODEX_PARENTS: &[&str] = &["%2Fetc", "%2Fetc%2Fcodex"];
    const ENV_PATH: &str = "%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service.d%2Fmodel.env";
    const DROP_IN_PATH: &str =
        "%2Fetc%2Fsystemd%2Fsystem%2Fconn-server.service.d%2F90-orbit-model.conf";
    const CODEX_PATH: &str = "%2Fetc%2Fcodex%2Fconfig.toml";
    const LEGACY_PATH: &str = "%2Fhome%2Fagent%2F.orbit-model.env";
    const CODEX_USER_DIR_PATH: &str = "%2Fhome%2Fagent%2F.codex";
    const CODEX_USER_PATH: &str = "%2Fhome%2Fagent%2F.codex%2Fconfig.toml";
    const CODEX_USER_BACKUP_PATH: &str = "%2Fhome%2Fagent%2F.codex%2Fconfig.toml.orbit-backup";

    fn file_resp(mode: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: file\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: {mode}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    fn exchange(
        fake: &orbit_incus::fake::Fake,
        method: &str,
        path: &str,
        headers: &[&str],
        body: &[u8],
        reply: &[u8],
    ) {
        fake.file_exchange(
            &format!("{method} /1.0/instances/demo/files?project=orbit-dev&path={path} HTTP/1.0"),
            headers,
            body,
            reply,
        );
    }

    /// The exchanges that ensure `target` holds `body` in the stopped container `demo`: a write when `held` is false,
    /// only the stat and read-back when it already holds it.
    fn expect_model_file(
        fake: &orbit_incus::fake::Fake,
        (target, parents, mode, body): (&str, &[&str], &str, &[u8]),
        held: bool,
    ) {
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange(fake, method, path, headers, body, reply);
        };
        // ensure_parents
        for p in parents {
            ex("HEAD", p, &[], b"", DIR);
        }
        if held {
            ex("HEAD", target, &[], b"", &file_resp(mode, b""));
            ex("GET", target, &[], b"", &file_resp(mode, body));
            return;
        }
        // ensure_file: missing leaf + parent dir check
        ex("HEAD", target, &[], b"", MISSING);
        ex("HEAD", parents[parents.len() - 1], &[], b"", DIR);
        // publish_file (stopped): leaf stat + put + readback
        ex("HEAD", target, &[], b"", MISSING);
        ex(
            "POST",
            target,
            &[
                "X-Incus-type: file",
                "X-Incus-uid: 0",
                "X-Incus-gid: 0",
                &format!("X-Incus-mode: {mode}"),
            ],
            body,
            OK,
        );
        ex("HEAD", target, &[], b"", &file_resp(mode, b""));
        // ensure_file readback
        ex("GET", target, &[], b"", &file_resp(mode, body));
    }

    fn model_credential(token: &str) -> Provision {
        Provision::Credential(Zeroizing::new(token.to_owned()))
    }

    /// A stopped container `demo` in `orbit-dev` and the model files for a fixture forwarder.
    fn model_files_fixture() -> (orbit_incus::fake::Fake, Provision, [Vec<u8>; 3]) {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/instances/demo?project=orbit-dev",
            serde_json::json!({"status": "Stopped"}),
        );
        let config = (GATEWAY, "fixture");
        let bodies = orbit_ai_forwarder::model_files(Some(config)).map(|(_, body)| {
            body.expect("enabled forwarding writes every file")
                .into_bytes()
        });
        (fake, model_credential(config.1), bodies)
    }

    #[test]
    fn sync_model_files_writes_conn_and_codex_files_and_removes_legacy_env() {
        let (fake, config, [env, drop_in, codex]) = model_files_fixture();
        let local = orbit_incus::Local::at(&fake.socket());
        for file in [
            (ENV_PATH, CONN_PARENTS, "0600", env.as_slice()),
            (DROP_IN_PATH, CONN_PARENTS, "0644", drop_in.as_slice()),
            (CODEX_PATH, CODEX_PARENTS, "0644", codex.as_slice()),
        ] {
            expect_model_file(&fake, file, false);
        }
        exchange(&fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", MISSING);
        // Legacy regular file in `/home/agent` is removed.
        exchange(
            &fake,
            "HEAD",
            LEGACY_PATH,
            &[],
            b"",
            &file_resp("0640", b""),
        );
        exchange(&fake, "DELETE", LEGACY_PATH, &[], b"", OK);

        assert!(
            sync_model_files(&local, "orbit-dev", "demo", GATEWAY, &config, true).expect("sync")
        );
        fake.assert_file_exchanges_finished();
    }

    /// An Instance whose Conn Server already has its model environment gains Codex's configuration without the restart
    /// that would end the turns its Conn Server runs.
    #[test]
    fn sync_model_files_adds_codex_config_without_a_conn_restart() {
        let (fake, config, [env, drop_in, codex]) = model_files_fixture();
        let local = orbit_incus::Local::at(&fake.socket());
        expect_model_file(&fake, (ENV_PATH, CONN_PARENTS, "0600", &env), true);
        expect_model_file(&fake, (DROP_IN_PATH, CONN_PARENTS, "0644", &drop_in), true);
        expect_model_file(&fake, (CODEX_PATH, CODEX_PARENTS, "0644", &codex), false);
        exchange(&fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", MISSING);
        exchange(&fake, "HEAD", LEGACY_PATH, &[], b"", MISSING);

        assert!(
            !sync_model_files(&local, "orbit-dev", "demo", GATEWAY, &config, true).expect("sync")
        );
        fake.assert_file_exchanges_finished();
    }

    /// `agent`'s file of `kind` holding `body`.
    fn agent_resp(kind: &str, mode: &str, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.0 200 OK\r\nX-Incus-type: {kind}\r\nX-Incus-uid: 2750\r\nX-Incus-gid: 2750\r\nX-Incus-mode: {mode}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    /// The user layer every Instance cloned from the earlier image holds: the obsolete provider and project trust.
    const IMAGE_USER_CONFIG: &str = "check_for_update_on_startup = false\nmodel_provider = \"orbit\"\n\n[model_providers.orbit]\nname = \"Orbit\"\nbase_url = \"http://10.253.0.1:8319/v1\"\nenv_key = \"ORBIT_MODEL_KEY\"\nwire_api = \"responses\"\nsupports_websockets = false\n\n[projects.\"/srv/workspace\"]\ntrust_level = \"trusted\"\n";

    /// An Instance cloned from the earlier image loses the obsolete provider from Codex's user layer, keeping its other
    /// settings, owner and mode, and its Conn Server keeps running.
    #[test]
    fn sync_model_files_removes_the_obsolete_codex_provider_without_a_conn_restart() {
        let (fake, config, [env, drop_in, codex]) = model_files_fixture();
        let local = orbit_incus::Local::at(&fake.socket());
        expect_model_file(&fake, (ENV_PATH, CONN_PARENTS, "0600", &env), true);
        expect_model_file(&fake, (DROP_IN_PATH, CONN_PARENTS, "0644", &drop_in), true);
        expect_model_file(&fake, (CODEX_PATH, CODEX_PARENTS, "0644", &codex), true);
        expect_user_config(&fake);
        expect_stopped_migration(&fake, OK, Some(&migrated()));
        exchange(&fake, "DELETE", CODEX_USER_BACKUP_PATH, &[], b"", OK);
        exchange(&fake, "HEAD", LEGACY_PATH, &[], b"", MISSING);

        assert!(
            !sync_model_files(&local, "orbit-dev", "demo", GATEWAY, &config, true).expect("sync")
        );
        fake.assert_file_exchanges_finished();
    }

    const AGENT_FILE: [&str; 4] = [
        "X-Incus-type: file",
        "X-Incus-uid: 2750",
        "X-Incus-gid: 2750",
        "X-Incus-mode: 0600",
    ];

    fn migrated() -> Vec<u8> {
        orbit_ai_forwarder::without_obsolete_codex_provider(IMAGE_USER_CONFIG)
            .unwrap()
            .into_bytes()
    }

    fn stopped_fake() -> orbit_incus::fake::Fake {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            "/1.0/instances/demo?project=orbit-dev",
            serde_json::json!({"status": "Stopped"}),
        );
        fake
    }

    fn migrate(fake: &orbit_incus::fake::Fake) -> Result<bool, String> {
        remove_obsolete_codex_provider(
            &orbit_incus::Local::at(&fake.socket()),
            "orbit-dev",
            "demo",
            Instant::now() + Duration::from_secs(5),
        )
    }

    /// `~/.codex` is agent's folder, no backup is there, and the configuration is the image's.
    fn expect_user_config(fake: &orbit_incus::fake::Fake) {
        let dir = agent_resp("directory", "0700", b"");
        exchange(fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", &dir);
        exchange(fake, "HEAD", CODEX_USER_BACKUP_PATH, &[], b"", MISSING);
        let held = agent_resp("file", "0600", b"");
        exchange(fake, "HEAD", CODEX_USER_PATH, &[], b"", &held);
        let original = agent_resp("file", "0600", IMAGE_USER_CONFIG.as_bytes());
        exchange(fake, "GET", CODEX_USER_PATH, &[], b"", &original);
    }

    /// The stopped container `demo` keeps the image's configuration as agent's backup and reads it back, then Incus
    /// removes the configuration and writes the migrated one, answering `reply`; `readback` is what it then holds.
    fn expect_stopped_migration(
        fake: &orbit_incus::fake::Fake,
        reply: &[u8],
        readback: Option<&[u8]>,
    ) {
        let at = |path, method, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange(fake, method, path, headers, body, reply);
        };
        let held = agent_resp("file", "0600", b"");
        let kept = backup_bytes(IMAGE_USER_CONFIG.as_bytes());
        at(CODEX_USER_BACKUP_PATH, "HEAD", &[], b"", MISSING);
        at(CODEX_USER_BACKUP_PATH, "POST", &AGENT_FILE, &kept, OK);
        at(CODEX_USER_BACKUP_PATH, "HEAD", &[], b"", &held);
        at(
            CODEX_USER_BACKUP_PATH,
            "GET",
            &[],
            b"",
            &agent_resp("file", "0600", &kept),
        );
        at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
        at(CODEX_USER_PATH, "DELETE", &[], b"", OK);
        at(CODEX_USER_PATH, "POST", &AGENT_FILE, &migrated(), reply);
        if let Some(readback) = readback {
            at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
            at(
                CODEX_USER_PATH,
                "GET",
                &[],
                b"",
                &agent_resp("file", "0600", readback),
            );
        }
    }

    /// A write that fails after a stopped container's file was removed, or that leaves a partial file (here a valid
    /// TOML prefix), fails the sync and keeps the original in the backup.
    #[test]
    fn a_failed_or_partial_codex_user_config_write_keeps_the_backup() {
        let error_reply = b"HTTP/1.0 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n";
        let partial = b"check_for_update_on_startup = false\n";
        for (reply, readback) in [(&error_reply[..], None), (OK, Some(&partial[..]))] {
            let fake = stopped_fake();
            expect_user_config(&fake);
            expect_stopped_migration(&fake, reply, readback);
            let error = migrate(&fake).expect_err("the write failed");
            assert!(error.contains(CODEX_USER_BACKUP), "{error}");
            fake.assert_file_exchanges_finished();
        }
    }

    fn owner(mode: u32) -> orbit_incus::FileOwner {
        orbit_incus::FileOwner {
            uid: 2750,
            gid: 2750,
            mode,
        }
    }

    fn held(bytes: &[u8]) -> Held {
        Held {
            bytes: bytes.to_vec(),
            owner: owner(0o600),
        }
    }

    #[test]
    fn a_backup_is_complete_only_with_its_own_digest() {
        let original = IMAGE_USER_CONFIG.as_bytes();
        let kept = backup_bytes(original);
        assert_eq!(backup_original(&kept), Some(original));
        assert_eq!(backup_original(&backup_bytes(b"")), Some(&b""[..]));
        for cut in [0, 1, original.len(), kept.len() - 1] {
            assert_eq!(backup_original(&kept[..cut]), None, "{cut}");
        }
        let mut longer = kept.clone();
        longer.push(b'\n');
        assert_eq!(backup_original(&longer), None);
        let mut edited = kept;
        edited[0] = b'#';
        assert_eq!(backup_original(&edited), None);
    }

    /// A complete backup goes only when the configuration is exactly the original or the migrated one with its owner
    /// and mode, comes back only when the configuration is gone, and stays beside anything else.
    #[test]
    fn a_complete_backup_is_dropped_only_beside_a_complete_configuration() {
        let original = IMAGE_USER_CONFIG.as_bytes();
        let migrated = migrated();
        let kept = held(&backup_bytes(original));
        assert_eq!(settle(&kept, None), Settle::Restore(original.to_vec()));
        assert_eq!(settle(&kept, Some(&held(original))), Settle::Drop);
        assert_eq!(settle(&kept, Some(&held(&migrated))), Settle::Drop);

        let toml_prefix = b"check_for_update_on_startup = false\n";
        assert!(migrated.starts_with(toml_prefix));
        let mut user_edit = migrated.clone();
        user_edit.extend_from_slice(b"model = \"gpt-6.2-sol\"\n");
        let other_mode = Held {
            owner: owner(0o644),
            ..held(&migrated)
        };
        for installed in [
            held(b""),
            held(toml_prefix),
            held(&original[..original.len() / 2]),
            held(&migrated[..migrated.len() - 1]),
            held(&user_edit),
            other_mode,
        ] {
            assert!(
                matches!(settle(&kept, Some(&installed)), Settle::Keep(_)),
                "{installed:?}"
            );
        }
    }

    /// A cut-short backup goes only beside the configuration it is a copy of, with its owner; it is never restored,
    /// and a file Orbit did not write stays.
    #[test]
    fn an_incomplete_backup_is_never_trusted() {
        let original = IMAGE_USER_CONFIG.as_bytes();
        let full = backup_bytes(original);
        for cut in [0, 40, original.len(), full.len() - 1] {
            let kept = held(&full[..cut]);
            assert_eq!(settle(&kept, Some(&held(original))), Settle::Drop, "{cut}");
            assert!(matches!(settle(&kept, None), Settle::Keep(_)), "{cut}");
            let mut edited = original.to_vec();
            edited.extend_from_slice(b"model = \"gpt-6.2-sol\"\n");
            if cut > original.len() {
                assert!(
                    matches!(settle(&kept, Some(&held(&edited))), Settle::Keep(_)),
                    "{cut}"
                );
            }
            let theirs = Held {
                owner: orbit_incus::FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o600,
                },
                ..kept
            };
            assert!(
                matches!(settle(&theirs, Some(&held(original))), Settle::Keep(_)),
                "{cut}"
            );
        }
        let foreign = held(b"# my notes\n");
        assert!(matches!(
            settle(&foreign, Some(&held(original))),
            Settle::Keep(_)
        ));
    }

    /// A configuration left partial beside a complete backup is left alone with the backup on every sync: nothing is
    /// written or removed.
    #[test]
    fn a_partial_configuration_keeps_both_files_on_every_sync() {
        let fake = stopped_fake();
        let kept = backup_bytes(IMAGE_USER_CONFIG.as_bytes());
        let held = agent_resp("file", "0600", b"");
        for _ in 0..2 {
            exchange(&fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", DIR);
            exchange(&fake, "HEAD", CODEX_USER_BACKUP_PATH, &[], b"", &held);
            exchange(
                &fake,
                "GET",
                CODEX_USER_BACKUP_PATH,
                &[],
                b"",
                &agent_resp("file", "0600", &kept),
            );
            exchange(&fake, "HEAD", CODEX_USER_PATH, &[], b"", &held);
            exchange(
                &fake,
                "GET",
                CODEX_USER_PATH,
                &[],
                b"",
                &agent_resp("file", "0600", b""),
            );
        }
        assert!(!migrate(&fake).expect("kept"));
        assert!(!migrate(&fake).expect("kept again"));
        fake.assert_file_exchanges_finished();
    }

    /// A complete backup with the configuration gone is put back, read back and dropped, and the migration completes.
    #[test]
    fn an_interrupted_migration_is_restored_and_completed() {
        let fake = stopped_fake();
        let original = IMAGE_USER_CONFIG.as_bytes();
        let kept = backup_bytes(original);
        let held = agent_resp("file", "0600", b"");
        let at = |path, method, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange(&fake, method, path, headers, body, reply);
        };
        at(CODEX_USER_DIR_PATH, "HEAD", &[], b"", DIR);
        at(CODEX_USER_BACKUP_PATH, "HEAD", &[], b"", &held);
        at(
            CODEX_USER_BACKUP_PATH,
            "GET",
            &[],
            b"",
            &agent_resp("file", "0600", &kept),
        );
        at(CODEX_USER_PATH, "HEAD", &[], b"", MISSING);
        // Restored as agent's, read back whole, then the backup goes.
        at(CODEX_USER_PATH, "HEAD", &[], b"", MISSING);
        at(CODEX_USER_PATH, "POST", &AGENT_FILE, original, OK);
        at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
        at(
            CODEX_USER_PATH,
            "GET",
            &[],
            b"",
            &agent_resp("file", "0600", original),
        );
        at(CODEX_USER_BACKUP_PATH, "DELETE", &[], b"", OK);
        // Then the migration runs as usual.
        at(CODEX_USER_PATH, "HEAD", &[], b"", &held);
        at(
            CODEX_USER_PATH,
            "GET",
            &[],
            b"",
            &agent_resp("file", "0600", original),
        );
        expect_stopped_migration(&fake, OK, Some(&migrated()));
        at(CODEX_USER_BACKUP_PATH, "DELETE", &[], b"", OK);

        assert!(migrate(&fake).expect("restored and migrated"));
        fake.assert_file_exchanges_finished();
    }

    /// A linked `config.toml` or `~/.codex` is never read or written.
    #[test]
    fn remove_obsolete_codex_provider_ignores_links() {
        let link = agent_resp("symlink", "0777", b"");
        for (dir, file) in [(DIR, Some(link.as_slice())), (link.as_slice(), None)] {
            let fake = orbit_incus::fake::Fake::new();
            let local = orbit_incus::Local::at(&fake.socket());
            exchange(&fake, "HEAD", CODEX_USER_DIR_PATH, &[], b"", dir);
            if let Some(file) = file {
                exchange(&fake, "HEAD", CODEX_USER_BACKUP_PATH, &[], b"", MISSING);
                exchange(&fake, "HEAD", CODEX_USER_PATH, &[], b"", file);
            }
            let changed = remove_obsolete_codex_provider(
                &local,
                "orbit-dev",
                "demo",
                Instant::now() + Duration::from_secs(5),
            )
            .expect("link ignored");
            assert!(!changed);
            fake.assert_file_exchanges_finished();
        }
    }

    #[test]
    fn remove_legacy_model_env_ignores_symlinks() {
        let fake = orbit_incus::fake::Fake::new();
        let local = orbit_incus::Local::at(&fake.socket());
        let symlink = b"HTTP/1.0 200 OK\r\nX-Incus-type: symlink\r\nX-Incus-uid: 2750\r\nX-Incus-gid: 2750\r\nX-Incus-mode: 0777\r\nContent-Length: 0\r\n\r\n";
        fake.file_exchange(
            "HEAD /1.0/instances/demo/files?project=orbit-dev&path=%2Fhome%2Fagent%2F.orbit-model.env HTTP/1.0",
            &[],
            b"",
            symlink,
        );
        let removed = remove_legacy_model_env(
            &local,
            "orbit-dev",
            "demo",
            Instant::now() + Duration::from_secs(5),
        )
        .expect("symlink ignored");
        assert!(!removed);
        fake.assert_file_exchanges_finished();
    }

    const INST_NAME: &str = "instance-7";
    const GATEWAY: Ipv4Addr = Ipv4Addr::new(10, 253, 7, 1);

    /// A Hub-issued credential for `container`: random on the Hub, fixed per `label` here.
    fn issued_for(container: &str, label: &str) -> String {
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        format!(
            "{container}.{}",
            URL_SAFE_NO_PAD.encode(Sha256::digest(label))
        )
    }

    /// A Hub-issued credential for `INST_NAME`.
    fn issued(label: &str) -> String {
        issued_for(INST_NAME, label)
    }
    const AGENT_HOME_PATH: &str = "%2Fhome%2Fagent";
    const CONN_ROOT_PATH: &str = "%2Fhome%2Fagent%2F.conn";
    const INST_CONN_DIR_PATH: &str = "%2Fhome%2Fagent%2F.conn%2Finstance-7";
    const INST_USERDATA_PATH: &str = "%2Fhome%2Fagent%2F.conn%2Finstance-7%2Fuserdata";
    const INST_SECRETS_PATH: &str = "%2Fhome%2Fagent%2F.conn%2Finstance-7%2Fuserdata%2Fsecrets";
    const INST_SETTINGS_PATH: &str =
        "%2Fhome%2Fagent%2F.conn%2Finstance-7%2Fuserdata%2Fsettings.json";
    const INST_AGY_SECRET_PATH: &str = "%2Fhome%2Fagent%2F.conn%2Finstance-7%2Fuserdata%2Fsecrets%2Fprovider-config-YW50aWdyYXZpdHk-YW50aWdyYXZpdHk-YXBpS2V5.bin";
    const AGENT_DIR_HEADERS: [&str; 4] = [
        "X-Incus-type: directory",
        "X-Incus-uid: 2750",
        "X-Incus-gid: 2750",
        "X-Incus-mode: 0755",
    ];
    const AGENT_PRIVATE_DIR_HEADERS: [&str; 4] = [
        "X-Incus-type: directory",
        "X-Incus-uid: 2750",
        "X-Incus-gid: 2750",
        "X-Incus-mode: 0700",
    ];

    fn exchange_for(
        fake: &orbit_incus::fake::Fake,
        instance: &str,
        method: &str,
        path: &str,
        headers: &[&str],
        body: &[u8],
        reply: &[u8],
    ) {
        fake.file_exchange(
            &format!(
                "{method} /1.0/instances/{instance}/files?project=orbit-dev&path={path} HTTP/1.0"
            ),
            headers,
            body,
            reply,
        );
    }

    fn stopped_instance_fake(instance: &str) -> orbit_incus::fake::Fake {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            &format!("/1.0/instances/{instance}?project=orbit-dev"),
            serde_json::json!({"status": "Stopped"}),
        );
        fake
    }

    fn expect_model_file_for(
        fake: &orbit_incus::fake::Fake,
        instance: &str,
        (target, parents, mode, body): (&str, &[&str], &str, &[u8]),
        held: bool,
    ) {
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(fake, instance, method, path, headers, body, reply);
        };
        for p in parents {
            ex("HEAD", p, &[], b"", DIR);
        }
        if held {
            ex("HEAD", target, &[], b"", &file_resp(mode, b""));
            ex("GET", target, &[], b"", &file_resp(mode, body));
            return;
        }
        ex("HEAD", target, &[], b"", MISSING);
        ex("HEAD", parents[parents.len() - 1], &[], b"", DIR);
        ex("HEAD", target, &[], b"", MISSING);
        ex(
            "POST",
            target,
            &[
                "X-Incus-type: file",
                "X-Incus-uid: 0",
                "X-Incus-gid: 0",
                &format!("X-Incus-mode: {mode}"),
            ],
            body,
            OK,
        );
        ex("HEAD", target, &[], b"", &file_resp(mode, b""));
        ex("GET", target, &[], b"", &file_resp(mode, body));
    }

    #[test]
    fn sync_model_files_provisions_fresh_dev_instance_conn_settings_and_secret() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let token = issued("1");
        let config = (Ipv4Addr::new(10, 253, 7, 1), token.as_str());
        let [env, drop_in, codex] = orbit_ai_forwarder::model_files(Some(config))
            .map(|(_, body)| body.unwrap().into_bytes());
        for file in [
            (ENV_PATH, CONN_PARENTS, "0600", env.as_slice()),
            (DROP_IN_PATH, CONN_PARENTS, "0644", drop_in.as_slice()),
            (CODEX_PATH, CODEX_PARENTS, "0644", codex.as_slice()),
        ] {
            expect_model_file_for(&fake, INST_NAME, file, false);
        }

        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        ex("HEAD", AGENT_HOME_PATH, &[], b"", &agent_dir);
        for (dir, headers, reply) in [
            (CONN_ROOT_PATH, &AGENT_DIR_HEADERS[..], &agent_dir),
            (INST_CONN_DIR_PATH, &AGENT_DIR_HEADERS[..], &agent_dir),
            (INST_USERDATA_PATH, &AGENT_DIR_HEADERS[..], &agent_dir),
            (
                INST_SECRETS_PATH,
                &AGENT_PRIVATE_DIR_HEADERS[..],
                &secret_dir,
            ),
        ] {
            ex("HEAD", dir, &[], b"", MISSING);
            ex("POST", dir, headers, b"", OK);
            ex("HEAD", dir, &[], b"", reply);
        }
        let orbit_ai_forwarder::ConnSettingsUpdate::Updated(settings_body) =
            orbit_ai_forwarder::reconcile_conn_settings(None)
        else {
            panic!("expected fresh settings");
        };
        assert!(
            !settings_body.contains(&token),
            "credential must never enter settings.json"
        );
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", MISSING);
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", MISSING);
        ex(
            "POST",
            INST_SETTINGS_PATH,
            &AGENT_FILE,
            settings_body.as_bytes(),
            OK,
        );
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", settings_body.as_bytes()),
        );

        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex(
            "POST",
            INST_AGY_SECRET_PATH,
            &AGENT_FILE,
            token.as_bytes(),
            OK,
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", token.as_bytes()),
        );

        ex("HEAD", CODEX_USER_DIR_PATH, &[], b"", MISSING);
        ex("HEAD", LEGACY_PATH, &[], b"", MISSING);

        assert!(
            sync_model_files(
                &local,
                "orbit-dev",
                INST_NAME,
                GATEWAY,
                &model_credential(&token),
                true
            )
            .expect("sync")
        );
        fake.assert_file_exchanges_finished();
    }

    /// The exchanges of a sync that finds `INST_NAME` already holding `token` in every model file, its Conn settings
    /// with unrelated user settings, and its Antigravity secret: every file is read, and none is written.
    fn expect_converged(fake: &orbit_incus::fake::Fake, token: &str) {
        let config = (GATEWAY, token);
        let [env, drop_in, codex] = orbit_ai_forwarder::model_files(Some(config))
            .map(|(_, body)| body.unwrap().into_bytes());
        for file in [
            (ENV_PATH, CONN_PARENTS, "0600", env.as_slice()),
            (DROP_IN_PATH, CONN_PARENTS, "0644", drop_in.as_slice()),
            (CODEX_PATH, CODEX_PARENTS, "0644", codex.as_slice()),
        ] {
            expect_model_file_for(fake, INST_NAME, file, true);
        }

        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");
        let existing_settings = serde_json::json!({
            "theme": "solarized",
            "providerInstances": {
                "claudeAgent": {"driver": "claudeAgent", "enabled": true, "config": {}},
                "codex": {"driver": "codex", "enabled": true, "config": {}},
                "personalAgy": {"driver": "antigravity", "enabled": false, "config": {"authMethod": "oauth-personal"}},
                "grok": {"driver": "grok", "enabled": true, "displayName": "My Grok", "config": {}},
                "antigravity": {
                    "driver": "antigravity",
                    "enabled": true,
                    "config": {
                        "authMethod": "gemini-api-key",
                        "apiKey": orbit_ai_forwarder::CONN_SETTINGS_REDACTION_MARKER
                    }
                }
            }
        })
        .to_string();
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(fake, INST_NAME, method, path, headers, body, reply);
        };
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", existing_settings.as_bytes()),
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", token.as_bytes()),
        );
        ex("HEAD", CODEX_USER_DIR_PATH, &[], b"", MISSING);
        ex("HEAD", LEGACY_PATH, &[], b"", MISSING);
    }

    #[test]
    fn sync_model_files_preserves_unrelated_settings_and_is_idempotent_on_repeat() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let token = issued("1");
        expect_converged(&fake, &token);
        assert!(
            !sync_model_files(
                &local,
                "orbit-dev",
                INST_NAME,
                GATEWAY,
                &model_credential(&token),
                true
            )
            .expect("idempotent"),
            "converged instance must not restart conn-server"
        );
        fake.assert_file_exchanges_finished();
    }

    /// A Hub that records one random credential per Instance, as `crates/ext-ai-router/src/credentials.rs` does: the
    /// first fetch issues it, later fetches return it, a revocation is durable, and the guard tag and model policy are
    /// separate from the credential.
    #[derive(Default)]
    struct FakeHub {
        records: std::cell::RefCell<std::collections::BTreeMap<i64, (Option<String>, bool)>>,
        issued: std::cell::Cell<u32>,
        unavailable: std::cell::Cell<bool>,
    }

    impl FakeHub {
        fn revoke(&self, id: i64) {
            self.records.borrow_mut().insert(id, (None, false));
        }

        /// Changes only the Hub's guard tag and model policy, as a policy update does.
        fn retag(&self, id: i64, guarded: bool) {
            if let Some(record) = self.records.borrow_mut().get_mut(&id) {
                record.1 = guarded;
            }
        }
    }

    impl CredentialSource for FakeHub {
        fn fetch(&self, id: i64) -> orbit_ai_forwarder::CredentialDecision {
            use orbit_ai_forwarder::{CredentialDecision, InstanceCredential};
            if self.unavailable.get() {
                return CredentialDecision::Unavailable;
            }
            let mut records = self.records.borrow_mut();
            let (credential, guarded) = records.entry(id).or_insert_with(|| {
                self.issued.set(self.issued.get() + 1);
                let label = format!("hub-{id}-{}", self.issued.get());
                (Some(issued_for(&format!("instance-{id}"), &label)), false)
            });
            match credential {
                Some(credential) => CredentialDecision::Issued {
                    instance_id: id,
                    credential: InstanceCredential::new(credential.clone()),
                    guarded: *guarded,
                },
                None => CredentialDecision::Revoked,
            }
        }
    }

    fn token_of(provision: Provision) -> String {
        match provision {
            Provision::Credential(token) => token.as_str().to_owned(),
            other => panic!("expected a credential: {other:?}"),
        }
    }

    fn guest_url(path: &str) -> String {
        format!("/1.0/instances/{INST_NAME}/files?project=orbit-dev&path={path}")
    }

    #[test]
    fn model_file_changes_invalidate_discovery_before_any_restart() {
        use super::super::conn::tests::provider_cache_miss;
        let fake = orbit_incus::fake::Fake::new();
        let project = "model-cache";
        let name = "instance-726";
        let url = |path: &str| format!("/1.0/instances/{name}/files?project={project}&path={path}");
        fake.insert(
            &format!("/1.0/instances/{name}?project={project}"),
            serde_json::json!({"status": "Running"}),
        );
        let local = orbit_incus::Local::at(&fake.socket());
        let unit = super::super::conn::UNIT_PATH.replace('/', "%2F");
        fake.put_guest_file(&url(&unit), (0, 0, 0o644), b"[Service]\n");
        assert!(provider_cache_miss(project, name));
        for (path, restart) in [(CODEX_PATH, false), (ENV_PATH, true)] {
            fake.put_guest_file(&url(path), (0, 0, 0o600), b"stale");
            let changed = sync_model_files(
                &local,
                project,
                name,
                Ipv4Addr::LOCALHOST,
                &Provision::Withdrawn,
                false,
            )
            .unwrap();
            assert_eq!(changed, restart);
            assert!(provider_cache_miss(project, name));
            assert_eq!(
                restart_conn_if_changed(&local, project, name, changed, || Ok(())).unwrap(),
                restart
            );
            assert!(
                !sync_model_files(
                    &local,
                    project,
                    name,
                    Ipv4Addr::LOCALHOST,
                    &Provision::Withdrawn,
                    false
                )
                .unwrap()
            );
            assert!(!provider_cache_miss(project, name));
        }
        super::super::conn::invalidate_providers(project, name);
    }

    #[test]
    fn services_route_sync_adds_lines_to_existing_container_and_restarts_once() {
        let fake = orbit_incus::fake::Fake::new();
        fake.insert(
            &format!("/1.0/instances/{INST_NAME}?project=orbit-dev"),
            serde_json::json!({"status": "Running"}),
        );
        fake.on_exec(|_, _| orbit_incus::fake::ExecReply::default());
        let local = orbit_incus::Local::at(&fake.socket());
        let hub = FakeHub::default();
        let token = token_of(provision(&hub, INST_NAME));
        let old = orbit_ai_forwarder::container_environment(GATEWAY, &token);
        let [_, drop_in, codex] = orbit_ai_forwarder::model_files(Some((GATEWAY, &token)));
        let unit = super::super::conn::UNIT_PATH.replace('/', "%2F");
        for (path, mode, body) in [
            (unit.as_str(), 0o644, "[Service]\n"),
            (ENV_PATH, 0o600, old.as_str()),
            (DROP_IN_PATH, 0o644, drop_in.1.as_deref().unwrap()),
            (CODEX_PATH, 0o644, codex.1.as_deref().unwrap()),
        ] {
            fake.put_guest_file(&guest_url(path), (0, 0, mode), body.as_bytes());
        }
        let mut restarts = 0;
        for expected in [true, false] {
            let changed = sync_model_files(
                &local,
                "orbit-dev",
                INST_NAME,
                GATEWAY,
                &provision(&hub, INST_NAME),
                true,
            )
            .unwrap();
            let restarted =
                restart_conn_if_changed(&local, "orbit-dev", INST_NAME, changed, || {
                    restarts += 1;
                    Ok(())
                })
                .unwrap();
            assert_eq!(restarted, expected);
        }
        assert_eq!(restarts, 1);
        let (owner, env) = fake.guest_file(&guest_url(ENV_PATH)).unwrap();
        assert_eq!(owner, (0, 0, 0o600));
        assert_eq!(
            env,
            format!("{old}ORBIT_SERVICES_URL=http://10.253.7.1:8319\n").as_bytes()
        );
    }

    /// Conn Server gets the device route from the environment its systemd unit already reads: the host's services door
    /// and the Instance's own credential, the same with model forwarding on or off.
    #[test]
    fn devices_wiring_gives_conn_server_the_door_and_its_own_credential() {
        let bridge = Ipv4Addr::new(10, 253, 7, 1);
        for models in [false, true] {
            let fake = stopped_instance_fake(INST_NAME);
            let local = orbit_incus::Local::at(&fake.socket());
            let hub = FakeHub::default();
            local
                .make_dir(
                    orbit_incus::FilePath::new("orbit-dev", INST_NAME, AGENT_HOME).unwrap(),
                    AGENT_DIR,
                    Instant::now() + Duration::from_secs(30),
                )
                .unwrap();
            let provision = provision(&hub, INST_NAME);
            assert_eq!(format!("{provision:?}"), "Credential(..)");
            sync_model_files(&local, "orbit-dev", INST_NAME, bridge, &provision, models).unwrap();
            let token = token_of(provision);
            let (owner, env) = fake.guest_file(&guest_url(ENV_PATH)).unwrap();
            // Only root reads the credential; systemd passes it to the service.
            assert_eq!(owner, (0, 0, 0o600));
            let env = String::from_utf8(env).unwrap();
            let orbit: Vec<_> = env.lines().filter(|l| l.starts_with("ORBIT_")).collect();
            assert_eq!(
                orbit,
                [
                    format!("ORBIT_MODEL_KEY={token}").as_str(),
                    "ORBIT_SERVICES_URL=http://10.253.7.1:8319"
                ]
            );
            assert!(!env.contains(&orbit_proto::device_relay::PORT.to_string()));
            let (_, drop_in) = fake.guest_file(&guest_url(DROP_IN_PATH)).unwrap();
            let drop_in = String::from_utf8(drop_in).unwrap();
            assert!(drop_in.contains(&format!(
                "EnvironmentFile=-{}",
                orbit_ai_forwarder::MODEL_ENV
            )));
            assert!(!drop_in.contains(&*token));
        }
    }

    #[test]
    fn services_route_no_credential_writes_no_services_lines() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let hub = FakeHub::default();
        local
            .make_dir(
                orbit_incus::FilePath::new("orbit-dev", INST_NAME, AGENT_HOME).unwrap(),
                AGENT_DIR,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap();
        let sync = || {
            sync_model_files(
                &local,
                "orbit-dev",
                INST_NAME,
                GATEWAY,
                &provision(&hub, INST_NAME),
                false,
            )
            .unwrap()
        };
        assert!(sync());
        let token = token_of(provision(&hub, INST_NAME));
        assert_eq!(
            fake.guest_file(&guest_url(ENV_PATH)).unwrap().1,
            format!("ORBIT_MODEL_KEY={token}\nORBIT_SERVICES_URL=http://10.253.7.1:8319\n")
                .as_bytes()
        );
        for path in [CODEX_PATH, INST_SETTINGS_PATH, INST_AGY_SECRET_PATH] {
            assert!(fake.guest_file(&guest_url(path)).is_none());
        }
        assert!(!sync());
        hub.revoke(7);
        assert!(sync());
        assert!(fake.guest_file(&guest_url(ENV_PATH)).is_none());
        assert!(fake.guest_file(&guest_url(DROP_IN_PATH)).is_none());
        assert!(!sync());
    }

    /// `default` and two siblings each receive their own Hub credential; a revoked sibling gets none on any later
    /// fetch (wake, reconciliation, restart), while the other sibling and `default` keep theirs; a name that is no
    /// Instance gets none, and a Hub that cannot answer leaves the decision open rather than deriving a key.
    #[test]
    fn provision_hands_each_instance_its_own_hub_credential_and_never_restores_a_revoked_one() {
        let hub = FakeHub::default();
        let default = token_of(provision(&hub, "instance-1"));
        let a = token_of(provision(&hub, "instance-2"));
        let b = token_of(provision(&hub, "instance-3"));
        assert!(default != a && a != b && default != b);
        assert!(orbit_ai_forwarder::is_placeholder_for(
            a.as_bytes(),
            "instance-2"
        ));

        hub.revoke(3);
        for _wake_reconcile_restart in 0..3 {
            assert_eq!(provision(&hub, "instance-3"), Provision::Withdrawn);
            assert_eq!(token_of(provision(&hub, "instance-2")), a);
            assert_eq!(token_of(provision(&hub, "instance-1")), default);
        }
        assert_eq!(provision(&hub, "demo"), Provision::Withdrawn);
        assert_eq!(provision(&hub, "instance-07"), Provision::Withdrawn);
        hub.unavailable.set(true);
        assert_eq!(provision(&hub, "instance-1"), Provision::Unknown);
    }

    /// A Hub answer that does not name the asking Instance never lands in its container.
    #[test]
    fn provision_refuses_a_credential_for_another_instance() {
        struct Crossed;
        impl CredentialSource for Crossed {
            fn fetch(&self, _: i64) -> orbit_ai_forwarder::CredentialDecision {
                orbit_ai_forwarder::CredentialDecision::Issued {
                    instance_id: 1,
                    credential: orbit_ai_forwarder::InstanceCredential::new(issued_for(
                        "instance-1",
                        "default",
                    )),
                    guarded: false,
                }
            }
        }
        assert_eq!(provision(&Crossed, "instance-2"), Provision::Unknown);
    }

    /// Changing the node's NATS seed neither issues, changes nor invalidates an active credential, nor restores a
    /// revoked one: provisioning reads only the Hub, and the Linux path no longer derives anything from the seed.
    #[test]
    fn a_node_seed_rotation_keeps_active_credentials_and_revocations() {
        let ctx = crate::executor::tests::ctx();
        std::fs::create_dir_all(&ctx.roles.state).unwrap();
        let hub = FakeHub::default();
        let rotate = |seed: &nkeys::KeyPair| {
            std::fs::write(&ctx.nats_credentials, seed.seed().unwrap()).unwrap();
        };
        rotate(&nkeys::KeyPair::new_user());
        let active = token_of(provision(&hub, "instance-2"));
        let _ = provision(&hub, "instance-3");
        hub.revoke(3);
        rotate(&nkeys::KeyPair::new_user());
        assert_eq!(token_of(provision(&hub, "instance-2")), active);
        assert_eq!(provision(&hub, "instance-3"), Provision::Withdrawn);
        assert_eq!(hub.issued.get(), 2, "a rotation issues nothing");
        // Without a Hub connection the node derives nothing from its seed.
        assert!(ctx.nats.is_none());
        assert_eq!(provision(&Hub(&ctx), "instance-2"), Provision::Unknown);
        let source = include_str!("rebind.rs");
        let linux = &source[..source.find("#[cfg(test)]").unwrap()];
        assert!(!linux.contains(concat!("orbit_ai_forwarder::", "placeholder(")));
        assert!(!linux.contains(concat!("nats_", "seed(")));
        let _ = std::fs::remove_dir_all(&ctx.roles.state);
    }

    /// A policy-only update (the Hub's guard tag or model policy) changes neither the credential nor any settings or
    /// secret byte, so the running Conn Server is not restarted: the forwarder applies the policy on its next request.
    #[test]
    fn a_policy_only_guard_update_hot_reloads_without_restarting_conn_server() {
        let hub = FakeHub::default();
        let before = token_of(provision(&hub, INST_NAME));
        hub.retag(7, true);
        let after = provision(&hub, INST_NAME);
        assert_eq!(token_of(after), before);

        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        expect_converged(&fake, &before);
        assert!(
            !sync_model_files(
                &local,
                "orbit-dev",
                INST_NAME,
                GATEWAY,
                &provision(&hub, INST_NAME),
                true,
            )
            .expect("policy-only sync"),
            "a policy-only update must not restart conn-server"
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn proxy_merge_annotation_only_copy_cannot_keep_a_foreign_key() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let source = issued_for("instance-1", "default");
        let files = orbit_ai_forwarder::annotation_files(GATEWAY, &source);
        let env = files[0].1.as_ref().unwrap();
        exchange_for(
            &fake,
            INST_NAME,
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env.as_bytes()),
        );
        assert!(holds_foreign_credential(&local, "orbit-dev", INST_NAME).unwrap());
        fake.assert_file_exchanges_finished();
    }

    /// A copy holding its source's credential (`default`'s, here `instance-1`) never keeps it, even while the Hub cannot
    /// answer: every Orbit-managed credential file goes, and the next answered sync writes the copy's own.
    #[test]
    fn an_unanswered_hub_removes_a_credential_copied_from_another_instance() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let source = issued_for("instance-1", "default");
        let env = orbit_ai_forwarder::container_environment(GATEWAY, &source);
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env.as_bytes()),
        );
        for path in [ENV_PATH, DROP_IN_PATH, CODEX_PATH] {
            ex("DELETE", path, &[], b"", OK);
        }
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex(
            "HEAD",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", b""),
        );
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", source.as_bytes()),
        );
        ex("DELETE", INST_AGY_SECRET_PATH, &[], b"", OK);
        ex("HEAD", CODEX_USER_DIR_PATH, &[], b"", MISSING);
        ex("HEAD", LEGACY_PATH, &[], b"", MISSING);
        assert!(
            sync_model_files(
                &local,
                "orbit-dev",
                INST_NAME,
                GATEWAY,
                &Provision::Unknown,
                true,
            )
            .expect("scrub")
        );
        fake.assert_file_exchanges_finished();
    }

    /// While the Hub cannot answer, a container keeps its own credential untouched, and nothing is written.
    #[test]
    fn an_unanswered_hub_keeps_the_containers_own_credential() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let own = issued("own");
        let env = orbit_ai_forwarder::container_environment(GATEWAY, &own);
        exchange_for(
            &fake,
            INST_NAME,
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env.as_bytes()),
        );
        assert!(
            !sync_model_files(
                &local,
                "orbit-dev",
                INST_NAME,
                GATEWAY,
                &Provision::Unknown,
                true,
            )
            .expect("keep")
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn sync_conn_provider_config_repairs_missing_or_rotated_credentials_and_preserves_user_keys() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");

        // 1. Existing instance with unrelated user settings + missing grok/antigravity + missing secret file.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let old_token = issued("old");
        let before = serde_json::json!({
            "theme": "nord",
            "providerInstances": {
                "claudeAgent": {"driver": "claudeAgent", "enabled": true, "config": {}}
            }
        })
        .to_string();
        let orbit_ai_forwarder::ConnSettingsUpdate::Updated(repaired) =
            orbit_ai_forwarder::reconcile_conn_settings(Some(&before))
        else {
            panic!("expected default providers added");
        };
        assert!(repaired.contains("\"theme\": \"nord\""));
        assert!(repaired.contains("\"claudeAgent\""));
        assert!(!repaired.contains(&old_token));
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", before.as_bytes()),
        );
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", &agent_file);
        ex("DELETE", INST_SETTINGS_PATH, &[], b"", OK);
        ex(
            "POST",
            INST_SETTINGS_PATH,
            &AGENT_FILE,
            repaired.as_bytes(),
            OK,
        );
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", repaired.as_bytes()),
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex(
            "POST",
            INST_AGY_SECRET_PATH,
            &AGENT_FILE,
            old_token.as_bytes(),
            OK,
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", old_token.as_bytes()),
        );
        assert!(
            sync_conn_provider_config(&local, "orbit-dev", INST_NAME, Some(&old_token), deadline)
                .expect("repair")
        );
        fake.assert_file_exchanges_finished();

        // 2. An explicit Hub reissue: settings.json stays untouched, the secret file takes the new credential.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let new_token = issued("new");
        assert_ne!(old_token, new_token);
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_SETTINGS_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", repaired.as_bytes()),
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", old_token.as_bytes()),
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex("DELETE", INST_AGY_SECRET_PATH, &[], b"", OK);
        ex(
            "POST",
            INST_AGY_SECRET_PATH,
            &AGENT_FILE,
            new_token.as_bytes(),
            OK,
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", new_token.as_bytes()),
        );
        assert!(
            sync_conn_provider_config(&local, "orbit-dev", INST_NAME, Some(&new_token), deadline)
                .expect("rotate")
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn sync_conn_provider_config_preserves_opt_outs_custom_auth_and_personal_api_key_without_restart()
     {
        let deadline = Instant::now() + Duration::from_secs(5);
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");
        let token = issued("1");

        // 1. Explicit opt-out + custom OAuth auth: neither settings nor secret is rewritten; no Conn restart.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let opted_out = serde_json::json!({
            "theme": "nord",
            "providerInstances": {
                "grok": {"driver": "grok", "enabled": false, "config": {}},
                "antigravity": {
                    "driver": "antigravity",
                    "enabled": true,
                    "config": {"authMethod": "oauth-personal"}
                }
            }
        })
        .to_string();
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            exchange_for(&fake, INST_NAME, "HEAD", dir, &[], b"", reply);
        }
        exchange_for(
            &fake,
            INST_NAME,
            "HEAD",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_file,
        );
        exchange_for(
            &fake,
            INST_NAME,
            "GET",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", opted_out.as_bytes()),
        );
        assert!(
            !sync_conn_provider_config(&local, "orbit-dev", INST_NAME, Some(&token), deadline)
                .expect("preserve opt-out and oauth"),
            "explicit user choice must not trigger a write or Conn restart"
        );
        fake.assert_file_exchanges_finished();

        // 2. Personal Gemini API key in the Antigravity secret file is never overwritten by Orbit's placeholder.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let with_api_key = serde_json::json!({
            "providerInstances": {
                "grok": {"driver": "grok", "enabled": true, "config": {}},
                "antigravity": {
                    "driver": "antigravity",
                    "enabled": true,
                    "config": {
                        "authMethod": "gemini-api-key",
                        "apiKey": orbit_ai_forwarder::CONN_SETTINGS_REDACTION_MARKER
                    }
                }
            }
        })
        .to_string();
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            exchange_for(&fake, INST_NAME, "HEAD", dir, &[], b"", reply);
        }
        exchange_for(
            &fake,
            INST_NAME,
            "HEAD",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_file,
        );
        exchange_for(
            &fake,
            INST_NAME,
            "GET",
            INST_SETTINGS_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", with_api_key.as_bytes()),
        );
        exchange_for(
            &fake,
            INST_NAME,
            "HEAD",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_file,
        );
        exchange_for(
            &fake,
            INST_NAME,
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", b"user-personal-gemini-key"),
        );
        assert!(
            !sync_conn_provider_config(&local, "orbit-dev", INST_NAME, Some(&token), deadline)
                .expect("preserve personal api key"),
            "personal user secret must survive sync untouched without restarting Conn"
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn sync_conn_provider_config_disable_removes_only_orbit_placeholder_and_ignores_symlinks() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");
        let link = agent_resp("symlink", "0777", b"");

        // Orbit placeholder is deleted when forwarding turns off.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let token = issued("1");
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            exchange_for(&fake, INST_NAME, "HEAD", dir, &[], b"", reply);
        }
        exchange_for(
            &fake,
            INST_NAME,
            "HEAD",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_file,
        );
        exchange_for(
            &fake,
            INST_NAME,
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", token.as_bytes()),
        );
        exchange_for(
            &fake,
            INST_NAME,
            "DELETE",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            OK,
        );
        assert!(
            sync_conn_provider_config(&local, "orbit-dev", INST_NAME, None, deadline)
                .expect("delete placeholder")
        );
        fake.assert_file_exchanges_finished();

        // A non-Orbit user key stays intact when forwarding is off.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            exchange_for(&fake, INST_NAME, "HEAD", dir, &[], b"", reply);
        }
        exchange_for(
            &fake,
            INST_NAME,
            "HEAD",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_file,
        );
        exchange_for(
            &fake,
            INST_NAME,
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", b"user-personal-gemini-key"),
        );
        assert!(
            !sync_conn_provider_config(&local, "orbit-dev", INST_NAME, None, deadline)
                .expect("keep user key")
        );
        fake.assert_file_exchanges_finished();

        // Symlinked state folder is never followed or written.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        exchange_for(
            &fake,
            INST_NAME,
            "HEAD",
            AGENT_HOME_PATH,
            &[],
            b"",
            &agent_dir,
        );
        exchange_for(&fake, INST_NAME, "HEAD", CONN_ROOT_PATH, &[], b"", &link);
        assert!(
            !sync_conn_provider_config(&local, "orbit-dev", INST_NAME, Some(&token), deadline)
                .expect("ignore symlink")
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn snapshot_secrets_strip_and_restore_model_env_and_antigravity_secret() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let deadline = Instant::now() + Duration::from_secs(5);
        let token = issued("snap");
        let env_body =
            orbit_ai_forwarder::container_environment(Ipv4Addr::new(10, 253, 7, 1), &token);
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };

        // Preflight reads every credential target and stats legacy env before any deletion.
        ex("HEAD", ENV_PATH, &[], b"", &file_resp("0600", b""));
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env_body.as_bytes()),
        );
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", token.as_bytes()),
        );
        ex("HEAD", LEGACY_PATH, &[], b"", MISSING);
        // Destructive deletes run only after preflight succeeds.
        ex("DELETE", ENV_PATH, &[], b"", OK);
        ex("DELETE", INST_AGY_SECRET_PATH, &[], b"", OK);

        let saved = pull_and_delete_snapshot_secrets(&local, "orbit-dev", INST_NAME, deadline)
            .expect("strip secrets");
        assert_eq!(saved.len(), 2);

        // Restore both with their exact original ownership and permissions.
        let root_file_headers = [
            "X-Incus-type: file",
            "X-Incus-uid: 0",
            "X-Incus-gid: 0",
            "X-Incus-mode: 0600",
        ];
        ex("HEAD", ENV_PATH, &[], b"", MISSING);
        ex(
            "POST",
            ENV_PATH,
            &root_file_headers,
            env_body.as_bytes(),
            OK,
        );
        ex("HEAD", ENV_PATH, &[], b"", &file_resp("0600", b""));
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env_body.as_bytes()),
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex(
            "POST",
            INST_AGY_SECRET_PATH,
            &AGENT_FILE,
            token.as_bytes(),
            OK,
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", token.as_bytes()),
        );

        restore_snapshot_secrets(&local, "orbit-dev", INST_NAME, &saved, deadline)
            .expect("restore secrets");
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn snapshot_secrets_preflight_fails_closed_on_oversized_auth_file_without_deleting() {
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let deadline = Instant::now() + Duration::from_secs(5);
        let token = issued("oversized");
        let env_body =
            orbit_ai_forwarder::container_environment(Ipv4Addr::new(10, 253, 7, 1), &token);
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");
        let marker = b"personal-oversized-secret-marker";
        let mut oversized = marker.to_vec();
        oversized.resize(CONN_SECRET_MAX + 1, b'x');
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };

        ex("HEAD", ENV_PATH, &[], b"", &file_resp("0600", b""));
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env_body.as_bytes()),
        );
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", &oversized),
        );

        let error = pull_and_delete_snapshot_secrets(&local, "orbit-dev", INST_NAME, deadline)
            .expect_err("oversized auth file must fail closed");
        assert!(error.contains("snapshot.secret_too_large"), "{error}");
        assert!(
            !error.contains("personal-oversized-secret-marker"),
            "error must not leak secret contents: {error}"
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn snapshot_secrets_preflight_and_legacy_delete_faults_preserve_personal_key() {
        let error_reply = b"HTTP/1.0 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n";
        let deadline = Instant::now() + Duration::from_secs(5);
        let token = issued("legacy-fault");
        let env_body =
            orbit_ai_forwarder::container_environment(Ipv4Addr::new(10, 253, 7, 1), &token);
        let personal_key = b"AIzaSy-personal-gemini-key-12345";
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");

        // 1. Legacy env stat fails during preflight: zero destructive calls run.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        ex("HEAD", ENV_PATH, &[], b"", &file_resp("0600", b""));
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env_body.as_bytes()),
        );
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", personal_key),
        );
        ex("HEAD", LEGACY_PATH, &[], b"", error_reply);

        let error = pull_and_delete_snapshot_secrets(&local, "orbit-dev", INST_NAME, deadline)
            .expect_err("legacy stat failure must abort before deleting");
        assert!(
            !error.contains("AIzaSy-personal-gemini-key-12345"),
            "{error}"
        );
        fake.assert_file_exchanges_finished();

        // 2. Legacy env delete fails: disposable legacy file is attempted first so neither
        //    MODEL_ENV nor the user's personal AGY key is ever deleted.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        ex("HEAD", ENV_PATH, &[], b"", &file_resp("0600", b""));
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env_body.as_bytes()),
        );
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", personal_key),
        );
        ex("HEAD", LEGACY_PATH, &[], b"", &file_resp("0640", b""));
        ex("DELETE", LEGACY_PATH, &[], b"", error_reply);

        let error = pull_and_delete_snapshot_secrets(&local, "orbit-dev", INST_NAME, deadline)
            .expect_err("legacy delete failure must abort before credential removal");
        assert!(
            !error.contains("AIzaSy-personal-gemini-key-12345"),
            "{error}"
        );
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn snapshot_secrets_partial_delete_failure_rolls_back_removed_and_ambiguous_personal_secret() {
        let error_reply = b"HTTP/1.0 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n";
        let deadline = Instant::now() + Duration::from_secs(5);
        let token = issued("rollback");
        let env_body =
            orbit_ai_forwarder::container_environment(Ipv4Addr::new(10, 253, 7, 1), &token);
        let personal_key = b"AIzaSy-personal-gemini-key-rollback";
        let agent_dir = agent_resp("directory", "0755", b"");
        let secret_dir = agent_resp("directory", "0700", b"");
        let agent_file = agent_resp("file", "0600", b"");
        let root_file_headers = [
            "X-Incus-type: file",
            "X-Incus-uid: 0",
            "X-Incus-gid: 0",
            "X-Incus-mode: 0600",
        ];

        // 1. DELETE of personal AGY secret errors after MODEL_ENV was removed, and stat confirms
        //    the personal secret was actually unlinked on Incus: rollback restores BOTH files.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        ex("HEAD", ENV_PATH, &[], b"", &file_resp("0600", b""));
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env_body.as_bytes()),
        );
        for (dir, reply) in [
            (AGENT_HOME_PATH, &agent_dir),
            (CONN_ROOT_PATH, &agent_dir),
            (INST_CONN_DIR_PATH, &agent_dir),
            (INST_USERDATA_PATH, &agent_dir),
            (INST_SECRETS_PATH, &secret_dir),
        ] {
            ex("HEAD", dir, &[], b"", reply);
        }
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", personal_key),
        );
        ex("HEAD", LEGACY_PATH, &[], b"", MISSING);
        ex("DELETE", ENV_PATH, &[], b"", OK);
        ex("DELETE", INST_AGY_SECRET_PATH, &[], b"", error_reply);
        // Ambiguous DELETE check sees the personal secret is gone -> included in rollback.
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        // Rollback restores MODEL_ENV, then personal AGY secret.
        ex("HEAD", ENV_PATH, &[], b"", MISSING);
        ex(
            "POST",
            ENV_PATH,
            &root_file_headers,
            env_body.as_bytes(),
            OK,
        );
        ex("HEAD", ENV_PATH, &[], b"", &file_resp("0600", b""));
        ex(
            "GET",
            ENV_PATH,
            &[],
            b"",
            &file_resp("0600", env_body.as_bytes()),
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex("POST", INST_AGY_SECRET_PATH, &AGENT_FILE, personal_key, OK);
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", personal_key),
        );

        let error = pull_and_delete_snapshot_secrets(&local, "orbit-dev", INST_NAME, deadline)
            .expect_err("incomplete credential removal must fail");
        assert!(
            !error.contains("AIzaSy-personal-gemini-key-rollback"),
            "{error}"
        );
        assert!(!error.contains(&token), "{error}");
        fake.assert_file_exchanges_finished();

        // 2. Rollback after personal secret was already deleted and a later removal fails: even if
        //    restoring MODEL_ENV fails, rollback still restores the personal AGY secret and reports
        //    only safe path errors.
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };
        let planned = vec![
            SnapshotSecret {
                path: orbit_ai_forwarder::MODEL_ENV.into(),
                bytes: Zeroizing::new(env_body.as_bytes().to_vec()),
                owner: orbit_incus::FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o600,
                },
            },
            SnapshotSecret {
                path: orbit_ai_forwarder::conn_antigravity_secret_path(INST_NAME).unwrap(),
                bytes: Zeroizing::new(personal_key.to_vec()),
                owner: AGENT_PRIVATE_FILE,
            },
            SnapshotSecret {
                path: orbit_ai_forwarder::LEGACY_MODEL_ENV.into(),
                bytes: Zeroizing::new(b"legacy".to_vec()),
                owner: AGENT_PRIVATE_FILE,
            },
        ];
        ex("DELETE", ENV_PATH, &[], b"", OK);
        ex("DELETE", INST_AGY_SECRET_PATH, &[], b"", OK);
        ex("DELETE", LEGACY_PATH, &[], b"", error_reply);
        ex("HEAD", LEGACY_PATH, &[], b"", &agent_file);
        // Rollback: MODEL_ENV restore fails, but personal AGY secret restore still runs and passes.
        ex("HEAD", ENV_PATH, &[], b"", MISSING);
        ex(
            "POST",
            ENV_PATH,
            &root_file_headers,
            env_body.as_bytes(),
            error_reply,
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex("POST", INST_AGY_SECRET_PATH, &AGENT_FILE, personal_key, OK);
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", personal_key),
        );

        let error = delete_planned_secrets(&local, "orbit-dev", INST_NAME, planned, deadline)
            .expect_err("later removal failure must fail and report partial restore error");
        assert!(error.contains("snapshot.restore_failed"), "{error}");
        assert!(error.contains(orbit_ai_forwarder::MODEL_ENV), "{error}");
        assert!(
            !error.contains("AIzaSy-personal-gemini-key-rollback"),
            "{error}"
        );
        assert!(!error.contains(&token), "{error}");
        fake.assert_file_exchanges_finished();
    }

    #[test]
    fn restore_snapshot_secrets_attempts_remaining_files_after_failure_with_safe_errors() {
        let error_reply = b"HTTP/1.0 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n";
        let fake = stopped_instance_fake(INST_NAME);
        let local = orbit_incus::Local::at(&fake.socket());
        let deadline = Instant::now() + Duration::from_secs(5);
        let token = issued("restore-fault");
        let env_body =
            orbit_ai_forwarder::container_environment(Ipv4Addr::new(10, 253, 7, 1), &token);
        let personal_key = b"AIzaSy-personal-gemini-key-99999";
        let agent_file = agent_resp("file", "0600", b"");
        let root_file_headers = [
            "X-Incus-type: file",
            "X-Incus-uid: 0",
            "X-Incus-gid: 0",
            "X-Incus-mode: 0600",
        ];
        let saved = vec![
            SnapshotSecret {
                path: orbit_ai_forwarder::MODEL_ENV.into(),
                bytes: Zeroizing::new(env_body.as_bytes().to_vec()),
                owner: orbit_incus::FileOwner {
                    uid: 0,
                    gid: 0,
                    mode: 0o600,
                },
            },
            SnapshotSecret {
                path: orbit_ai_forwarder::conn_antigravity_secret_path(INST_NAME).unwrap(),
                bytes: Zeroizing::new(personal_key.to_vec()),
                owner: AGENT_PRIVATE_FILE,
            },
        ];
        let ex = |method, path, headers: &[&str], body: &[u8], reply: &[u8]| {
            exchange_for(&fake, INST_NAME, method, path, headers, body, reply);
        };

        // First file restore fails; second file (personal AGY key) must still be restored and verified.
        ex("HEAD", ENV_PATH, &[], b"", MISSING);
        ex(
            "POST",
            ENV_PATH,
            &root_file_headers,
            env_body.as_bytes(),
            error_reply,
        );
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", MISSING);
        ex("POST", INST_AGY_SECRET_PATH, &AGENT_FILE, personal_key, OK);
        ex("HEAD", INST_AGY_SECRET_PATH, &[], b"", &agent_file);
        ex(
            "GET",
            INST_AGY_SECRET_PATH,
            &[],
            b"",
            &agent_resp("file", "0600", personal_key),
        );

        let error = restore_snapshot_secrets(&local, "orbit-dev", INST_NAME, &saved, deadline)
            .expect_err("failed MODEL_ENV restore must report error");
        assert!(error.contains("snapshot.restore_failed"), "{error}");
        assert!(error.contains(orbit_ai_forwarder::MODEL_ENV), "{error}");
        assert!(
            !error.contains("AIzaSy-personal-gemini-key-99999"),
            "error must not leak personal key: {error}"
        );
        assert!(
            !error.contains(&token),
            "error must not leak token: {error}"
        );
        fake.assert_file_exchanges_finished();
    }
}
