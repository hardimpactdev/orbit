//! Guarded Caddy publication: single Caddyfiles, site folders, and reloads under one private root-owned `flock`.
//! The live name is never a validation path.
//!
//! Ported from `apps/agent/crates/host/src/caddy_publish.rs` and `apps/agent/src/commands/caddy.rs` (`lock_at`, Orbit
//! `feat/gateway-rust-migration`). Omega hands file content over in memory (a [`crate::NodeSystem`] blob), names the
//! Caddy binary and validation environment (an adopted Caddy runs the node's own binary with `HOME`; managed Caddy runs
//! its pinned binary with `XDG_CONFIG_HOME` / `XDG_DATA_HOME`), locks on the node's private root-owned lock file
//! (`/run/lock/<prefix>/caddy.lock`), and reloads through `systemctl`. The symlink guard is left out: Omega's
//! [`crate::file_read`] reads no link revisions, and every Caddyfile Orbit publishes is a plain file.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, DirBuilder, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{
    chown, fchown, DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::fs::{Identity, NOFOLLOW};
use crate::publish::file::{file_publish, FileMode};
use crate::{
    absolute, file_read, invalid, lock_private, parse, sha256, BlobRef, Failure, FileLock, Ids,
    Owner, Read, System, DIGEST, LOCK_WAIT, NAME,
};

/// A systemd service name.
fn unit_name(unit: &str) -> bool {
    unit.len() <= 200
        && !unit.starts_with('-')
        && unit.strip_suffix(".service").is_some_and(|stem| {
            !stem.is_empty()
                && stem
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@_.:-".contains(&b))
        })
}

/// Only the Caddy user's own home/XDG directory variables may be passed to `caddy validate`.
fn valid_env_entry(entry: &str) -> bool {
    let Some((key, value)) = entry.split_once('=') else {
        return false;
    };
    matches!(key, "HOME" | "XDG_CONFIG_HOME" | "XDG_DATA_HOME") && absolute(value)
}

/// When a Caddy publication or reload step reloads the systemd unit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CaddyReload {
    /// Always reload the unit (default, matching Orbit's `caddy_publish`).
    #[default]
    Always,
    /// Reload when this publish changed or removed at least one file.
    IfChanged,
    /// Reload when the unit is currently active (`systemctl is-active --quiet`).
    IfActive,
    /// Reload when this publish changed or removed a file and the unit is currently active.
    IfChangedAndActive,
    /// Do not reload; the caller reloads later under the same lock.
    None,
}

impl CaddyReload {
    /// The JSON string spelling accepted by [`caddy_publish`] and [`caddy_sites_publish`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Always => "always",
            Self::IfChanged => "if_changed",
            Self::IfActive => "if_active",
            Self::IfChangedAndActive => "if_changed_and_active",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Copy)]
enum Mutation {
    Changed,
    Unchanged,
}

/// Result of [`caddy_sites_publish`] / [`caddy_sites_publish_locked`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SitesPublished {
    /// Sorted filenames currently desired under the published prefix(es).
    pub sites: Vec<String>,
    /// Filenames written or updated by this publish.
    pub changed: Vec<String>,
    /// Filenames removed by this publish.
    pub removed: Vec<String>,
    /// Whether `systemctl reload` ran.
    pub reloaded: bool,
    /// SHA-256 revision of `(caddyfile, sites_dir)` verified after reload.
    pub revision: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    lock: String,
    content: BlobRef,
    guard: Guard,
    owner: Owner,
    validator_user: String,
    /// The Caddy binary that validates, as absolute path.
    binary: String,
    /// `HOME` for the validation, the Caddy user's home (used when `env` is omitted).
    home: String,
    /// Optional `KEY=VALUE` entries (`HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`) for validation.
    #[serde(default)]
    env: Option<Vec<String>>,
    unit: String,
    replace: Replace,
    #[serde(default)]
    reload: CaddyReload,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SitesInput {
    caddyfile: String,
    sites_dir: String,
    lock: String,
    /// Filename prefixes owned by this publish; every `*.caddy` matching any prefix is converged to `desired`, and
    /// files with other prefixes are kept untouched.
    prefixes: Vec<String>,
    desired: BTreeMap<String, BlobRef>,
    #[serde(default)]
    guard: SitesGuard,
    owner: Owner,
    validator_user: String,
    binary: String,
    home: String,
    #[serde(default)]
    env: Option<Vec<String>>,
    unit: String,
    #[serde(default)]
    reload: CaddyReload,
}

/// What the caller read at the live path before it rendered the new content.
#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Guard {
    Absent,
    Present { sha256: String },
}

impl Guard {
    fn valid(&self) -> bool {
        match self {
            Self::Absent => true,
            Self::Present { sha256 } => DIGEST.is_match(sha256),
        }
    }

    fn matches(&self, read: &Read) -> bool {
        match (self, read) {
            (Self::Absent, Read::Absent) => true,
            (
                Self::Present { sha256 },
                Read::Present {
                    kind: "file",
                    sha256: Some(held),
                    ..
                },
            ) => sha256 == held,
            _ => false,
        }
    }
}

/// What revision of `(caddyfile, sites_dir)` the caller expects before publishing site files.
#[derive(Default, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum SitesGuard {
    /// Read the starting revision under the lock and guard against changes across validation and reload.
    #[default]
    Current,
    /// Refuse with `owned_revision_conflict` unless `(caddyfile, sites_dir)` holds this exact revision (or already
    /// holds the desired site files).
    Revision { sha256: String },
}

impl SitesGuard {
    fn valid(&self) -> bool {
        match self {
            Self::Current => true,
            Self::Revision { sha256 } => DIGEST.is_match(sha256),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Replace {
    Always,
    IfDifferent,
}

#[derive(PartialEq, Eq)]
struct Live {
    read: Read,
    identity: Option<Identity>,
}

fn identity(meta: &fs::Metadata) -> Identity {
    (meta.dev(), meta.ino())
}

fn entry(path: &Path) -> io::Result<Option<Identity>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(identity(&meta))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl Live {
    fn read(system: &impl System, path: &str) -> Result<Self, Failure> {
        let local = system.path(path);
        let before = entry(&local).map_err(write_failure)?;
        let read = file_read(system, &json!({ "path": path }))?;
        let after = entry(&local).map_err(write_failure)?;
        if before != after || after.is_none() != matches!(read, Read::Absent) {
            return Err(conflict());
        }
        Ok(Self {
            read,
            identity: after,
        })
    }

    fn is_desired(&self, digest: &str, ids: Ids) -> bool {
        matches!(&self.read, Read::Present { kind: "file", sha256: Some(held), uid, gid, mode, .. }
            if held == digest && *uid == ids.uid && *gid == ids.gid && u32::from_str_radix(mode, 8) == Ok(ids.mode))
    }

    fn file_sha256(&self) -> Option<&str> {
        match &self.read {
            Read::Present {
                kind: "file",
                sha256: Some(digest),
                ..
            } => Some(digest.as_str()),
            _ => None,
        }
    }
}

/// Snapshot of the live Caddyfile and all non-dot `*.caddy` files in `sites_dir`.
#[derive(PartialEq, Eq)]
struct LiveSites {
    caddyfile: Live,
    sites: BTreeMap<String, Live>,
    revision: String,
}

impl LiveSites {
    fn read(system: &impl System, caddyfile: &str, sites_dir: &str) -> Result<Self, Failure> {
        let live_caddyfile = Live::read(system, caddyfile)?;
        let cf_digest = live_caddyfile.file_sha256().ok_or_else(|| {
            Failure::new(
                "config.write_failed",
                format!("{caddyfile} is not a readable regular file"),
            )
        })?;
        let mut names = list_caddy_files(&system.path(sites_dir)).map_err(write_failure)?;
        names.sort();
        let mut sites = BTreeMap::new();
        let mut manifest = format!("caddyfile:{cf_digest}\n");
        for name in names {
            let path = format!("{sites_dir}/{name}");
            let live = Live::read(system, &path)?;
            let digest = live.file_sha256().ok_or_else(|| {
                Failure::new(
                    "config.write_failed",
                    format!("{path} is not a readable regular file"),
                )
            })?;
            let _ = writeln!(manifest, "site:{name}:{digest}");
            sites.insert(name, live);
        }
        let revision = sha256(manifest.as_bytes());
        Ok(Self {
            caddyfile: live_caddyfile,
            sites,
            revision,
        })
    }
}

fn list_caddy_files(dir: &Path) -> io::Result<Vec<String>> {
    let mut names = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        if let Ok(name) = item.file_name().into_string() {
            if name.strip_suffix(".caddy").is_some() && !name.starts_with('.') {
                names.push(name);
            }
        }
    }
    names.sort();
    Ok(names)
}

/// One reserved sibling per live path. The lock makes it safe to discard an interrupted staging attempt.
/// No live entry needs rollback: before the rename it is the old entry, and after the rename it is validated.
struct Candidate {
    path: PathBuf,
    file: File,
}

impl Candidate {
    fn create(path: PathBuf, content: &[u8], ids: Ids) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(meta)
                if meta.is_file()
                    && meta.uid() == ids.uid
                    && meta.nlink() == 1
                    && meta.mode() & 0o022 == 0 =>
            {
                fs::remove_file(&path)?;
            }
            Ok(_) => {
                return Err(io::Error::other(
                    "the reserved candidate name holds an unrelated entry",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(NOFOLLOW)
            .open(&path)?;
        let mut candidate = Self { path, file };
        fchown(&candidate.file, Some(ids.uid), Some(ids.gid))?;
        candidate
            .file
            .set_permissions(fs::Permissions::from_mode(ids.mode))?;
        candidate.file.write_all(content)?;
        candidate.file.sync_all()?;
        Ok(candidate)
    }

    fn identity(&self) -> io::Result<Identity> {
        Ok(identity(&self.file.metadata()?))
    }
}

impl Drop for Candidate {
    fn drop(&mut self) {
        if let Ok(held) = self.identity() {
            if entry(&self.path).is_ok_and(|at_path| at_path == Some(held)) {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Reserved staging directory beside `sites/` for validating a candidate Caddyfile + site set under the lock.
struct StagedDir {
    path: PathBuf,
    id: Identity,
}

impl StagedDir {
    fn create(path: PathBuf, ids: Ids) -> io::Result<Self> {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() && meta.uid() == ids.uid && meta.mode() & 0o022 == 0 => {
                fs::remove_dir_all(&path)?;
            }
            Ok(_) => {
                return Err(io::Error::other(
                    "the reserved staging directory holds an unrelated entry",
                ))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        DirBuilder::new().mode(0o750).create(&path)?;
        chown(&path, Some(ids.uid), Some(ids.gid))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
        let meta = fs::symlink_metadata(&path)?;
        Ok(Self {
            path,
            id: identity(&meta),
        })
    }

    fn write_file(&self, name: &str, content: &[u8], ids: Ids) -> io::Result<()> {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(NOFOLLOW)
            .open(self.path.join(name))?;
        fchown(&file, Some(ids.uid), Some(ids.gid))?;
        file.set_permissions(fs::Permissions::from_mode(ids.mode))?;
        file.write_all(content)?;
        file.sync_all()
    }
}

impl Drop for StagedDir {
    fn drop(&mut self) {
        if entry(&self.path).is_ok_and(|at_path| at_path == Some(self.id)) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Used directly as the adapter passed to Result::map_err"
)]
fn write_failure(error: io::Error) -> Failure {
    Failure::new("config.write_failed", error.to_string())
}

fn conflict() -> Failure {
    Failure::new(
        "owned_revision_conflict",
        "the live configuration changed outside the guarded revision",
    )
}

fn check_lock_matches(
    system: &impl System,
    lock_path: &str,
    lock: &FileLock,
) -> Result<(), Failure> {
    if lock.path() != system.path(lock_path) {
        return Err(Failure::new(
            "host.lock_invalid",
            "the held lock does not match the publication lock path",
        ));
    }
    Ok(())
}

fn validator_env(home: &str, env: Option<&[String]>) -> Result<Vec<String>, Failure> {
    match env {
        None => Ok(vec![format!("HOME={home}")]),
        Some(entries) if !entries.is_empty() && entries.iter().all(|e| valid_env_entry(e)) => {
            Ok(entries.to_vec())
        }
        Some(_) => Err(invalid("Caddy validation environment")),
    }
}

fn validate_config(
    system: &impl System,
    validator_user: &str,
    env: &[String],
    binary: &str,
    config_path: &str,
) -> Result<(), Failure> {
    let mut argv = vec![
        "runuser".to_owned(),
        "-u".to_owned(),
        validator_user.to_owned(),
        "--".to_owned(),
        "env".to_owned(),
    ];
    argv.extend(env.iter().cloned());
    argv.extend([
        binary.to_owned(),
        "validate".to_owned(),
        "--config".to_owned(),
        config_path.to_owned(),
        "--adapter".to_owned(),
        "caddyfile".to_owned(),
    ]);
    system.change(60, &argv).map_err(|detail| {
        Failure::new(
            "config.validate_failed",
            format!("Caddy did not validate the candidate: {detail}"),
        )
    })?;
    Ok(())
}

fn unit_active(system: &impl System, unit: &str) -> bool {
    system
        .change(
            10,
            &crate::strings(&["systemctl", "is-active", "--quiet", unit]),
        )
        .is_ok()
}

fn reload_unit(system: &impl System, unit: &str) -> Result<(), Failure> {
    system
        .change(60, &crate::strings(&["systemctl", "reload", unit]))
        .map(|_| ())
        .map_err(|detail| {
            Failure::new(
                "config.load_failed",
                format!("could not reload the installed configuration: {detail}"),
            )
        })
}

fn maybe_reload(
    system: &impl System,
    unit: &str,
    mode: CaddyReload,
    mutation: Mutation,
) -> Result<bool, Failure> {
    let mutated = matches!(mutation, Mutation::Changed);
    let run = match mode {
        CaddyReload::Always => true,
        CaddyReload::IfChanged => mutated,
        CaddyReload::IfActive => unit_active(system, unit),
        CaddyReload::IfChangedAndActive => mutated && unit_active(system, unit),
        CaddyReload::None => false,
    };
    if run {
        reload_unit(system, unit)?;
    }
    Ok(run)
}

fn check_owner_dir(folder: &Path, uid: u32) -> Result<(), Failure> {
    let meta = fs::symlink_metadata(folder).map_err(write_failure)?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(invalid(
            "configuration parent must be controlled by the file owner",
        ));
    }
    Ok(())
}

fn valid_site_name(name: &str) -> bool {
    name.strip_suffix(".caddy").is_some()
        && !name.starts_with('.')
        && !name.contains(['/', '\0', '\n'])
        && name.len() <= 255
}

fn valid_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && !prefix.starts_with('.')
        && !prefix.contains(['/', '\0', '\n'])
        && prefix.len() <= 255
}

fn matches_any_prefix(name: &str, prefixes: &[String]) -> bool {
    prefixes.iter().any(|prefix| name.starts_with(prefix))
}

/// Acquires the private root-owned Caddy lock (`input.lock`) and publishes one Caddyfile with revision guard,
/// validation as `validator_user` under a reserved candidate name, atomic rename, reload per `input.reload`, and
/// post-reload verification. Answers `1` when it promoted the candidate, `0` when the live file already held it and
/// `replace` is `if_different`.
///
/// # Errors
///
/// `host.input_invalid`; `host.content_missing`; the private lock's failures (`host.lock_invalid`, `host.lock_busy`,
/// `host.lock_failed`); `owned_revision_conflict` when the live file holds neither the guarded revision nor the new
/// bytes, or changes during publication; `config.write_failed`, `config.validate_failed`, `config.load_failed`, or
/// `config.verify_failed`.
pub fn caddy_publish(system: &impl System, input: &Value) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    validate_file_input(&input)?;
    let (uid, gid) = system.root_ids();
    let lock = lock_private(system, &input.lock, uid, gid, LOCK_WAIT)?;
    publish_file_locked(system, &input, &lock)
}

/// Same as [`caddy_publish`], when the caller already holds the private Caddy publication lock (`lock`).
///
/// # Errors
///
/// Same as [`caddy_publish`], plus `host.lock_invalid` if `lock` does not hold `input.lock`.
pub fn caddy_publish_locked(
    system: &impl System,
    input: &Value,
    lock: &FileLock,
) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    validate_file_input(&input)?;
    check_lock_matches(system, &input.lock, lock)?;
    publish_file_locked(system, &input, lock)
}

fn validate_file_input(input: &Input) -> Result<(), Failure> {
    let relative = Path::new(&input.path);
    let lock_path = Path::new(&input.lock);
    if !absolute(&input.path)
        || !absolute(&input.lock)
        || !absolute(&input.binary)
        || !absolute(&input.home)
        || relative == lock_path
        || !input.owner.valid()
        || input.owner.mode != "0640"
        || !input.guard.valid()
        || !NAME.is_match(&input.validator_user)
        || !unit_name(&input.unit)
    {
        return Err(invalid("staged Caddy publication"));
    }
    let _ = validator_env(&input.home, input.env.as_deref())?;
    Ok(())
}

fn publish_file_locked(
    system: &impl System,
    input: &Input,
    _lock: &FileLock,
) -> Result<u32, Failure> {
    let relative = Path::new(&input.path);
    let lock_path = Path::new(&input.lock);
    let env = validator_env(&input.home, input.env.as_deref())?;
    let ids = input.owner.ids(system, "config.write_failed")?;
    let content = input.content.bytes(system)?;
    let digest = &input.content.blob.sha256;
    let parent = relative
        .parent()
        .ok_or_else(|| invalid("configuration parent"))?;
    let folder = system.path(
        parent
            .to_str()
            .ok_or_else(|| invalid("configuration parent"))?,
    );
    check_owner_dir(&folder, ids.uid)?;

    let name = format!(".candidate-{}", sha256(input.path.as_bytes()));
    let candidate_path = parent.join(name);
    if candidate_path == lock_path || candidate_path == relative {
        return Err(invalid("publication path aliases the reserved candidate"));
    }
    let candidate_name = candidate_path
        .to_str()
        .ok_or_else(|| invalid("candidate path"))?;

    let live = Live::read(system, &input.path)?;
    let desired = live.is_desired(digest, ids);
    if !desired && !input.guard.matches(&live.read) {
        return Err(conflict());
    }
    let staged =
        Candidate::create(system.path(candidate_name), &content, ids).map_err(write_failure)?;
    let staged_id = staged.identity().map_err(write_failure)?;
    validate_config(
        system,
        &input.validator_user,
        &env,
        &input.binary,
        candidate_name,
    )?;

    let checked = Live::read(system, candidate_name)?;
    if checked.identity != Some(staged_id) || !checked.is_desired(digest, ids) {
        return Err(Failure::new(
            "config.validate_failed",
            "the staged candidate changed during validation",
        ));
    }
    if Live::read(system, &input.path)? != live {
        return Err(conflict());
    }
    let promote = matches!(input.replace, Replace::Always) || !desired;
    let expected_inode = if promote {
        fs::rename(&staged.path, system.path(&input.path)).map_err(write_failure)?;
        system.sync_dir(&folder).map_err(write_failure)?;
        Some(staged_id)
    } else {
        live.identity
    };
    drop(staged);

    let mutation = if promote {
        Mutation::Changed
    } else {
        Mutation::Unchanged
    };
    let _ = maybe_reload(system, &input.unit, input.reload, mutation)?;

    let installed = Live::read(system, &input.path).map_err(|_| {
        Failure::new(
            "config.verify_failed",
            "could not read the file after reload",
        )
    })?;
    if installed.identity != expected_inode || !installed.is_desired(digest, ids) {
        return Err(Failure::new(
            "config.verify_failed",
            "the installed configuration changed across reload",
        ));
    }
    Ok(u32::from(promote))
}

/// Computes the deterministic SHA-256 revision of `(caddyfile, sites_dir)` for use as a `SitesGuard::Revision`.
///
/// # Errors
///
/// `host.input_invalid`, `config.write_failed`, or `owned_revision_conflict` if a file changed while read.
pub fn caddy_sites_revision(
    system: &impl System,
    caddyfile: &str,
    sites_dir: &str,
) -> Result<String, Failure> {
    if !absolute(caddyfile) || !absolute(sites_dir) {
        return Err(invalid("Caddy sites revision paths"));
    }
    Ok(LiveSites::read(system, caddyfile, sites_dir)?.revision)
}

/// Acquires the private root-owned Caddy lock (`input.lock`) and converges every `*.caddy` file in `sites_dir`
/// matching `input.prefixes` to `input.desired`, preserving files with other prefixes. Validates the complete staged
/// configuration as `validator_user` before swapping, checks the revision guard before and after validation, reloads
/// per `input.reload`, and verifies the installed files after reload.
///
/// # Errors
///
/// `host.input_invalid`, `host.content_missing`, lock failures, `owned_revision_conflict`, `config.write_failed`,
/// `config.validate_failed`, `config.load_failed`, or `config.verify_failed`.
pub fn caddy_sites_publish(system: &impl System, input: &Value) -> Result<SitesPublished, Failure> {
    let input: SitesInput = parse(input)?;
    validate_sites_input(&input)?;
    let (uid, gid) = system.root_ids();
    let lock = lock_private(system, &input.lock, uid, gid, LOCK_WAIT)?;
    publish_sites_locked(system, &input, &lock)
}

/// Same as [`caddy_sites_publish`], when the caller already holds the private Caddy publication lock (`lock`).
///
/// # Errors
///
/// Same as [`caddy_sites_publish`], plus `host.lock_invalid` if `lock` does not hold `input.lock`.
pub fn caddy_sites_publish_locked(
    system: &impl System,
    input: &Value,
    lock: &FileLock,
) -> Result<SitesPublished, Failure> {
    let input: SitesInput = parse(input)?;
    validate_sites_input(&input)?;
    check_lock_matches(system, &input.lock, lock)?;
    publish_sites_locked(system, &input, lock)
}

fn validate_sites_input(input: &SitesInput) -> Result<(), Failure> {
    if !absolute(&input.caddyfile)
        || !absolute(&input.sites_dir)
        || !absolute(&input.lock)
        || !absolute(&input.binary)
        || !absolute(&input.home)
        || input.prefixes.is_empty()
        || !input.prefixes.iter().all(|p| valid_prefix(p))
        || !input
            .desired
            .keys()
            .all(|name| valid_site_name(name) && matches_any_prefix(name, &input.prefixes))
        || !input.owner.valid()
        || input.owner.mode != "0640"
        || !input.guard.valid()
        || !NAME.is_match(&input.validator_user)
        || !unit_name(&input.unit)
    {
        return Err(invalid("staged Caddy site publication"));
    }
    let _ = validator_env(&input.home, input.env.as_deref())?;
    Ok(())
}

fn publish_sites_locked(
    system: &impl System,
    input: &SitesInput,
    _lock: &FileLock,
) -> Result<SitesPublished, Failure> {
    let env = validator_env(&input.home, input.env.as_deref())?;
    let ids = input.owner.ids(system, "config.write_failed")?;
    let mut desired: BTreeMap<String, (Vec<u8>, String)> = BTreeMap::new();
    for (name, blob) in &input.desired {
        let bytes = blob.bytes(system)?;
        desired.insert(name.clone(), (bytes, blob.blob.sha256.clone()));
    }

    let sites_rel = Path::new(&input.sites_dir);
    let sites_parent = sites_rel
        .parent()
        .ok_or_else(|| invalid("sites parent directory"))?;
    let sites_parent_str = sites_parent
        .to_str()
        .ok_or_else(|| invalid("sites parent directory"))?;
    check_owner_dir(&system.path(&input.sites_dir), ids.uid)?;
    check_owner_dir(&system.path(sites_parent_str), ids.uid)?;

    let live = LiveSites::read(system, &input.caddyfile, &input.sites_dir)?;
    let desired_already = desired.iter().all(|(name, (_, digest))| {
        live.sites
            .get(name)
            .is_some_and(|held| held.is_desired(digest, ids))
    }) && live
        .sites
        .keys()
        .filter(|name| matches_any_prefix(name, &input.prefixes))
        .all(|name| desired.contains_key(name));

    if let SitesGuard::Revision { sha256: expected } = &input.guard {
        if !desired_already && &live.revision != expected {
            return Err(conflict());
        }
    }

    let staged_name = format!(".candidate-sites-{}", sha256(input.sites_dir.as_bytes()));
    let staged_logical = sites_parent.join(&staged_name);
    let staged_logical_str = staged_logical
        .to_str()
        .ok_or_else(|| invalid("staged sites path"))?;
    let staged = StagedDir::create(system.path(staged_logical_str), ids).map_err(write_failure)?;

    for name in live
        .sites
        .keys()
        .filter(|name| !matches_any_prefix(name, &input.prefixes))
    {
        let content =
            fs::read(system.path(&format!("{}/{name}", input.sites_dir))).map_err(write_failure)?;
        staged
            .write_file(name, &content, ids)
            .map_err(write_failure)?;
    }
    for (name, (bytes, _)) in &desired {
        staged.write_file(name, bytes, ids).map_err(write_failure)?;
    }
    let live_cf_text = fs::read_to_string(system.path(&input.caddyfile)).map_err(write_failure)?;
    let import = format!("import {}/*.caddy", input.sites_dir);
    if !live_cf_text.contains(&import) {
        return Err(Failure::new(
            "config.validate_failed",
            format!("the Caddyfile does not import {}/*.caddy", input.sites_dir),
        ));
    }
    let candidate_cf =
        live_cf_text.replace(&import, &format!("import {staged_logical_str}/*.caddy"));
    staged
        .write_file("Caddyfile", candidate_cf.as_bytes(), ids)
        .map_err(write_failure)?;

    let candidate_cf_logical = format!("{staged_logical_str}/Caddyfile");
    validate_config(
        system,
        &input.validator_user,
        &env,
        &input.binary,
        &candidate_cf_logical,
    )?;

    if LiveSites::read(system, &input.caddyfile, &input.sites_dir)? != live {
        return Err(conflict());
    }

    let mut changed = Vec::new();
    let mut expected_inodes: BTreeMap<String, Option<Identity>> = BTreeMap::new();
    for (name, (bytes, digest)) in &desired {
        if let Some(held) = live.sites.get(name) {
            if held.is_desired(digest, ids) {
                expected_inodes.insert(name.clone(), held.identity);
                continue;
            }
        }
        let target = system.path(&format!("{}/{name}", input.sites_dir));
        file_publish(
            &target,
            bytes,
            FileMode {
                owner: Some((ids.uid, ids.gid)),
                mode: ids.mode,
            },
        )
        .map_err(write_failure)?;
        expected_inodes.insert(name.clone(), entry(&target).map_err(write_failure)?);
        changed.push(name.clone());
    }

    let mut removed = Vec::new();
    for name in live
        .sites
        .keys()
        .filter(|name| matches_any_prefix(name, &input.prefixes) && !desired.contains_key(*name))
    {
        fs::remove_file(system.path(&format!("{}/{name}", input.sites_dir)))
            .map_err(write_failure)?;
        removed.push(name.clone());
    }
    if !changed.is_empty() || !removed.is_empty() {
        system
            .sync_dir(&system.path(&input.sites_dir))
            .map_err(write_failure)?;
    }
    drop(staged);

    let mutation = if !changed.is_empty() || !removed.is_empty() {
        Mutation::Changed
    } else {
        Mutation::Unchanged
    };
    let reloaded = maybe_reload(system, &input.unit, input.reload, mutation)?;

    let installed = LiveSites::read(system, &input.caddyfile, &input.sites_dir).map_err(|_| {
        Failure::new(
            "config.verify_failed",
            "could not read the configuration after reload",
        )
    })?;
    let sites_ok = installed.caddyfile == live.caddyfile
        && desired.iter().all(|(name, (_, digest))| {
            installed.sites.get(name).is_some_and(|held| {
                held.identity == expected_inodes.get(name).copied().flatten()
                    && held.is_desired(digest, ids)
            })
        })
        && removed
            .iter()
            .all(|name| !installed.sites.contains_key(name));
    if !sites_ok {
        return Err(Failure::new(
            "config.verify_failed",
            "the installed configuration changed across reload",
        ));
    }

    Ok(SitesPublished {
        sites: desired.keys().cloned().collect(),
        changed,
        removed,
        reloaded,
        revision: installed.revision,
    })
}

/// Acquires the private root-owned Caddy lock (`lock_path`) and reloads `unit` according to `mode` (`Always` or
/// `IfActive`). Answers whether `systemctl reload` ran.
///
/// # Errors
///
/// `host.input_invalid`, lock failures, or `config.load_failed`.
pub fn caddy_reload(
    system: &impl System,
    unit: &str,
    lock_path: &str,
    mode: CaddyReload,
) -> Result<bool, Failure> {
    if !unit_name(unit) || !absolute(lock_path) {
        return Err(invalid("Caddy reload input"));
    }
    let (uid, gid) = system.root_ids();
    let lock = lock_private(system, lock_path, uid, gid, LOCK_WAIT)?;
    caddy_reload_locked(system, unit, lock_path, mode, &lock)
}

/// Reloads `unit` according to `mode` while the caller holds `lock` for `lock_path`.
///
/// # Errors
///
/// `host.input_invalid`, `host.lock_invalid`, or `config.load_failed`.
pub fn caddy_reload_locked(
    system: &impl System,
    unit: &str,
    lock_path: &str,
    mode: CaddyReload,
    lock: &FileLock,
) -> Result<bool, Failure> {
    if !unit_name(unit) || !absolute(lock_path) {
        return Err(invalid("Caddy reload input"));
    }
    check_lock_matches(system, lock_path, lock)?;
    maybe_reload(system, unit, mode, Mutation::Changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const LOCK_PATH: &str = "/run/lock/orbit/caddy.lock";

    /// A scratch root whose commands are recorded; validation fails when any candidate file holds `bad`.
    struct Scratch {
        root: tempfile::TempDir,
        blobs: HashMap<String, Vec<u8>>,
        ran: RefCell<Vec<Vec<String>>>,
        active: bool,
        uid: u32,
        gid: u32,
    }

    impl Scratch {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir_all(root.path().join("etc/caddy/sites")).unwrap();
            fs::create_dir_all(root.path().join("run/lock")).unwrap();
            fs::set_permissions(
                root.path().join("etc/caddy"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            fs::set_permissions(
                root.path().join("etc/caddy/sites"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            let meta = fs::metadata(root.path()).unwrap();
            Self {
                root,
                blobs: HashMap::new(),
                ran: RefCell::new(Vec::new()),
                active: true,
                uid: meta.uid(),
                gid: meta.gid(),
            }
        }

        fn blob(&mut self, content: &[u8]) -> Value {
            let digest = sha256(content);
            self.blobs.insert(digest.clone(), content.to_vec());
            json!({"blob": {"sha256": digest}})
        }

        fn live(&self) -> PathBuf {
            self.root.path().join("etc/caddy/Caddyfile")
        }

        fn sites_dir(&self) -> PathBuf {
            self.root.path().join("etc/caddy/sites")
        }

        fn input(&mut self, content: &[u8], guard: &Value) -> Value {
            json!({
                "path": "/etc/caddy/Caddyfile", "lock": LOCK_PATH,
                "content": self.blob(content), "guard": guard,
                "owner": {"user": "me", "group": "me", "mode": "0640"},
                "validator_user": "caddy", "binary": "/usr/bin/caddy", "home": "/var/lib/caddy",
                "unit": "caddy.service", "replace": "if_different",
            })
        }

        fn sites_input(&mut self, prefix: &str, desired: &[(&str, &[u8])], guard: &Value) -> Value {
            let mut map = serde_json::Map::new();
            for (name, bytes) in desired {
                map.insert((*name).to_owned(), self.blob(bytes));
            }
            json!({
                "caddyfile": "/etc/caddy/Caddyfile",
                "sites_dir": "/etc/caddy/sites",
                "lock": LOCK_PATH,
                "prefixes": [prefix],
                "desired": Value::Object(map),
                "guard": guard,
                "owner": {"user": "me", "group": "me", "mode": "0640"},
                "validator_user": "caddy",
                "binary": "/usr/bin/caddy",
                "home": "/var/lib/caddy",
                "unit": "caddy.service",
                "reload": "if_changed",
            })
        }
    }

    impl System for Scratch {
        fn root(&self) -> &Path {
            self.root.path()
        }
        fn root_ids(&self) -> (u32, u32) {
            (self.uid, self.gid)
        }
        fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
            self.ran.borrow_mut().push(argv.to_vec());
            if argv.first().map(String::as_str) == Some("systemctl")
                && argv.get(1).map(String::as_str) == Some("is-active")
            {
                return if self.active {
                    Ok(String::new())
                } else {
                    Err(String::new())
                };
            }
            if argv.iter().any(|a| a == "validate") {
                let candidate = self.path(&argv[argv.len() - 3]);
                let text = fs::read_to_string(&candidate).unwrap();
                if text.starts_with("bad") {
                    return Err("Error: adapting config".into());
                }
                if let Some(dir) = candidate.parent() {
                    for entry in fs::read_dir(dir).unwrap().flatten() {
                        if entry.path().extension().and_then(|e| e.to_str()) == Some("caddy")
                            && fs::read(entry.path()).unwrap().starts_with(b"bad")
                        {
                            return Err("Error: adapting site".into());
                        }
                    }
                }
            }
            Ok(String::new())
        }
        fn run_clean(
            &self,
            _limit: std::time::Duration,
            _argv: &[String],
        ) -> Result<String, String> {
            Ok(String::new())
        }
        fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
            self.blobs
                .get(sha256)
                .cloned()
                .ok_or_else(|| "missing".into())
        }
        fn user(&self, _name: &str) -> Result<u32, String> {
            Ok(self.uid)
        }
        fn group(&self, _name: &str) -> Result<u32, String> {
            Ok(self.gid)
        }
    }

    fn guard_of(content: &[u8]) -> Value {
        json!({"state": "present", "sha256": sha256(content)})
    }

    #[test]
    fn publishes_over_the_guarded_revision_validates_first_and_reloads() {
        let mut s = Scratch::new();
        fs::write(s.live(), b"old").unwrap();
        let input = s.input(b"new", &guard_of(b"old"));
        assert_eq!(caddy_publish(&s, &input).unwrap(), 1);
        assert_eq!(fs::read(s.live()).unwrap(), b"new");
        assert_eq!(fs::metadata(s.live()).unwrap().mode() & 0o777, 0o640);
        assert_eq!(
            fs::metadata(s.path("/run/lock/orbit")).unwrap().mode() & 0o7777,
            0o700
        );
        assert_eq!(
            fs::metadata(s.path(LOCK_PATH)).unwrap().mode() & 0o7777,
            0o600
        );
        let ran = s.ran.borrow();
        assert!(ran[0].contains(&"validate".to_owned()));
        // The validation never names the live path.
        assert!(!ran[0].iter().any(|a| a == "/etc/caddy/Caddyfile"));
        assert_eq!(ran[1], ["systemctl", "reload", "caddy.service"]);
    }

    #[test]
    fn refuses_a_live_file_that_changed_since_the_caller_read_it() {
        let mut s = Scratch::new();
        fs::write(s.live(), b"changed by someone else").unwrap();
        let input = s.input(b"new", &guard_of(b"old"));
        let error = caddy_publish(&s, &input).unwrap_err();
        assert_eq!(error.code, "owned_revision_conflict");
        assert_eq!(fs::read(s.live()).unwrap(), b"changed by someone else");
        assert!(s.ran.borrow().is_empty());
    }

    #[test]
    fn a_failed_validation_leaves_the_live_file_and_no_candidate() {
        let mut s = Scratch::new();
        fs::write(s.live(), b"old").unwrap();
        let input = s.input(b"bad config", &guard_of(b"old"));
        assert_eq!(
            caddy_publish(&s, &input).unwrap_err().code,
            "config.validate_failed"
        );
        assert_eq!(fs::read(s.live()).unwrap(), b"old");
        let left: Vec<_> = fs::read_dir(s.root.path().join("etc/caddy"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with(".candidate"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(
            s.ran.borrow().len(),
            1,
            "no reload after a failed validation"
        );
    }

    #[test]
    fn the_same_bytes_are_kept_and_only_reloaded() {
        let mut s = Scratch::new();
        fs::write(s.live(), b"same").unwrap();
        fs::set_permissions(s.live(), fs::Permissions::from_mode(0o640)).unwrap();
        // The guard may name an older revision: the live file already holds the new bytes.
        let input = s.input(b"same", &guard_of(b"older"));
        assert_eq!(caddy_publish(&s, &input).unwrap(), 0);
        assert_eq!(s.ran.borrow().last().unwrap()[1], "reload");
    }

    #[test]
    fn if_changed_and_active_skips_reload_when_inactive_or_unchanged() {
        let mut s = Scratch::new();
        s.active = false;
        let mut input = s.input(b"first", &json!({"state": "absent"}));
        input["reload"] = json!("if_changed_and_active");
        assert_eq!(caddy_publish(&s, &input).unwrap(), 1);
        assert_eq!(fs::read(s.live()).unwrap(), b"first");
        assert!(
            !s.ran
                .borrow()
                .iter()
                .any(|cmd| cmd.get(1).map(String::as_str) == Some("reload")),
            "inactive unit must not be reloaded"
        );

        s.active = true;
        s.ran.borrow_mut().clear();
        let mut same = s.input(b"first", &guard_of(b"first"));
        same["reload"] = json!("if_changed_and_active");
        assert_eq!(caddy_publish(&s, &same).unwrap(), 0);
        assert!(
            !s.ran
                .borrow()
                .iter()
                .any(|cmd| cmd.get(1).map(String::as_str) == Some("reload")),
            "unchanged file must not reload"
        );
    }

    #[test]
    fn sites_publish_refuses_stale_revision_and_preserves_other_prefixes() {
        let mut s = Scratch::new();
        fs::write(s.live(), b"{\n}\nimport /etc/caddy/sites/*.caddy\n").unwrap();
        fs::set_permissions(s.live(), fs::Permissions::from_mode(0o640)).unwrap();
        fs::write(s.sites_dir().join("websocket-registry.caddy"), b"# ws\n").unwrap();
        fs::set_permissions(
            s.sites_dir().join("websocket-registry.caddy"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();

        let rev1 = caddy_sites_revision(&s, "/etc/caddy/Caddyfile", "/etc/caddy/sites").unwrap();
        let input1 = s.sites_input(
            "route-",
            &[("route-a.test.caddy", b"https://a.test {}\n")],
            &json!({"state": "revision", "sha256": rev1}),
        );
        let out = caddy_sites_publish(&s, &input1).unwrap();
        assert_eq!(out.changed, vec!["route-a.test.caddy"]);
        assert!(out.reloaded);
        assert_ne!(out.revision, rev1);
        assert_eq!(
            fs::read(s.sites_dir().join("websocket-registry.caddy")).unwrap(),
            b"# ws\n"
        );

        // Stale revision guard (rev1) is refused without touching live files or reloading.
        s.ran.borrow_mut().clear();
        let stale = s.sites_input(
            "route-",
            &[("route-b.test.caddy", b"https://b.test {}\n")],
            &json!({"state": "revision", "sha256": rev1}),
        );
        assert_eq!(
            caddy_sites_publish(&s, &stale).unwrap_err().code,
            "owned_revision_conflict"
        );
        assert!(s.ran.borrow().is_empty());
        assert!(s.sites_dir().join("route-a.test.caddy").exists());
        assert!(!s.sites_dir().join("route-b.test.caddy").exists());

        // Validation failure leaves live files untouched and cleans up the staging folder.
        let bad = s.sites_input(
            "route-",
            &[("route-a.test.caddy", b"bad syntax\n")],
            &json!({"state": "revision", "sha256": out.revision}),
        );
        assert_eq!(
            caddy_sites_publish(&s, &bad).unwrap_err().code,
            "config.validate_failed"
        );
        assert_eq!(
            fs::read(s.sites_dir().join("route-a.test.caddy")).unwrap(),
            b"https://a.test {}\n"
        );
        assert!(!fs::read_dir(s.root.path().join("etc/caddy"))
            .unwrap()
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .any(|n| n.starts_with(".candidate")));
    }

    #[test]
    fn parallel_caddyfile_and_sites_publish_never_interleave() {
        struct SharedScratch {
            root: PathBuf,
            blobs: Mutex<HashMap<String, Vec<u8>>>,
            in_critical: AtomicUsize,
            interleaved: AtomicBool,
            uid: u32,
            gid: u32,
        }

        impl System for SharedScratch {
            fn root(&self) -> &Path {
                &self.root
            }
            fn root_ids(&self) -> (u32, u32) {
                (self.uid, self.gid)
            }
            fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
                // Both validate and reload run inside the Caddy publication lock; if two writers ever enter together,
                // mark interleaved.
                if argv.iter().any(|a| a == "validate" || a == "reload") {
                    if self.in_critical.fetch_add(1, Ordering::SeqCst) > 0 {
                        self.interleaved.store(true, Ordering::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(8));
                    self.in_critical.fetch_sub(1, Ordering::SeqCst);
                }
                Ok(String::new())
            }
            fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
                Ok(String::new())
            }
            fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
                self.blobs
                    .lock()
                    .unwrap()
                    .get(sha256)
                    .cloned()
                    .ok_or_else(|| "missing".into())
            }
            fn user(&self, _name: &str) -> Result<u32, String> {
                Ok(self.uid)
            }
            fn group(&self, _name: &str) -> Result<u32, String> {
                Ok(self.gid)
            }
        }

        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("etc/caddy/sites")).unwrap();
        fs::create_dir_all(dir.path().join("run/lock")).unwrap();
        fs::set_permissions(
            dir.path().join("etc/caddy"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fs::set_permissions(
            dir.path().join("etc/caddy/sites"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let base_cf = b"{\n\thttp_port 80\n}\nimport /etc/caddy/sites/*.caddy\n";
        fs::write(dir.path().join("etc/caddy/Caddyfile"), base_cf).unwrap();
        fs::set_permissions(
            dir.path().join("etc/caddy/Caddyfile"),
            fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        let meta = fs::metadata(dir.path()).unwrap();
        let shared = Arc::new(SharedScratch {
            root: dir.path().to_path_buf(),
            blobs: Mutex::new(HashMap::new()),
            in_critical: AtomicUsize::new(0),
            interleaved: AtomicBool::new(false),
            uid: meta.uid(),
            gid: meta.gid(),
        });
        let put = |s: &SharedScratch, bytes: &[u8]| {
            let digest = sha256(bytes);
            s.blobs
                .lock()
                .unwrap()
                .insert(digest.clone(), bytes.to_vec());
            json!({"blob": {"sha256": digest}})
        };

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let s1 = Arc::clone(&shared);
        let b1 = Arc::clone(&barrier);
        let role_thread = std::thread::spawn(move || {
            b1.wait();
            for i in 0..8 {
                let cf = format!(
                    "{{\n\thttp_port {}\n}}\nimport /etc/caddy/sites/*.caddy\n",
                    8080 + i
                );
                let live = fs::read(s1.path("/etc/caddy/Caddyfile")).unwrap();
                let input = json!({
                    "path": "/etc/caddy/Caddyfile",
                    "lock": LOCK_PATH,
                    "content": put(&s1, cf.as_bytes()),
                    "guard": {"state": "present", "sha256": sha256(&live)},
                    "owner": {"user": "me", "group": "me", "mode": "0640"},
                    "validator_user": "caddy",
                    "binary": "/usr/bin/caddy",
                    "home": "/var/lib/caddy",
                    "unit": "caddy.service",
                    "replace": "if_different",
                    "reload": "if_changed_and_active",
                });
                caddy_publish(&*s1, &input).unwrap();
            }
        });
        let s2 = Arc::clone(&shared);
        let b2 = Arc::clone(&barrier);
        let route_thread = std::thread::spawn(move || {
            b2.wait();
            for i in 0..8 {
                let site = format!("https://r{i}.test {{\n\trespond \"ok\"\n}}\n");
                let input = json!({
                    "caddyfile": "/etc/caddy/Caddyfile",
                    "sites_dir": "/etc/caddy/sites",
                    "lock": LOCK_PATH,
                    "prefixes": ["route-"],
                    "desired": { format!("route-r{i}.test.caddy"): put(&s2, site.as_bytes()) },
                    "owner": {"user": "me", "group": "me", "mode": "0640"},
                    "validator_user": "caddy",
                    "binary": "/usr/bin/caddy",
                    "home": "/var/lib/caddy",
                    "unit": "caddy.service",
                    "reload": "if_changed",
                });
                caddy_sites_publish(&*s2, &input).unwrap();
            }
        });
        role_thread.join().unwrap();
        route_thread.join().unwrap();

        assert!(
            !shared.interleaved.load(Ordering::SeqCst),
            "role converge and route converge interleaved inside Caddy publication"
        );
        assert!(shared
            .path("/etc/caddy/sites/route-r7.test.caddy")
            .is_file());
        assert!(fs::read_to_string(shared.path("/etc/caddy/Caddyfile"))
            .unwrap()
            .contains("http_port 8087"));
    }

    #[test]
    fn checks_its_input() {
        let mut s = Scratch::new();
        let mut input = s.input(b"x", &json!({"state": "absent"}));
        input["unit"] = json!("caddy; rm");
        assert_eq!(
            caddy_publish(&s, &input).unwrap_err().code,
            "host.input_invalid"
        );
        let mut input = s.input(b"x", &json!({"state": "absent"}));
        input["owner"]["mode"] = json!("0644");
        assert_eq!(
            caddy_publish(&s, &input).unwrap_err().code,
            "host.input_invalid"
        );
        let mut input = s.input(b"x", &json!({"state": "absent"}));
        input["env"] = json!(["LD_PRELOAD=/tmp/evil.so"]);
        assert_eq!(
            caddy_publish(&s, &input).unwrap_err().code,
            "host.input_invalid"
        );
        let mut input = s.input(b"x", &json!({"state": "absent"}));
        input["lock"] = json!("relative.lock");
        assert_eq!(
            caddy_publish(&s, &input).unwrap_err().code,
            "host.input_invalid"
        );
    }
}
