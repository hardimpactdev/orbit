//! Single-file publication under config.apply. The live name is never a validation path.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::config::{load, Load, Unit, Validator, UNIT};
use crate::fs::{Identity, NOFOLLOW};
use crate::{
    absolute, file_read, invalid, lock, parse, sha256, BlobRef, Failure, Ids, Owner, Read, System,
    DIGEST, NAME,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    lock: String,
    content: BlobRef,
    guard: Guard,
    owner: Owner,
    validator_user: String,
    unit: String,
    replace: Replace,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Guard {
    Absent,
    Present(Revision),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum Revision {
    File { sha256: String },
    Symlink { link_sha256: String },
}

impl Guard {
    fn valid(&self) -> bool {
        match self {
            Self::Absent => true,
            Self::Present(
                Revision::File { sha256 }
                | Revision::Symlink {
                    link_sha256: sha256,
                },
            ) => DIGEST.is_match(sha256),
        }
    }

    fn matches(&self, read: &Read) -> bool {
        match (self, read) {
            (Self::Absent, Read::Absent) => true,
            (
                Self::Present(Revision::File { sha256 }),
                Read::Present {
                    kind: "file",
                    sha256: Some(held),
                    ..
                },
            )
            | (
                Self::Present(Revision::Symlink {
                    link_sha256: sha256,
                }),
                Read::Present {
                    kind: "symlink",
                    link_sha256: Some(held),
                    ..
                },
            ) => sha256 == held,
            _ => false,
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
        let read = file_read(system, &json!({"path":path,"link_revision":true}))?;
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

#[expect(clippy::needless_pass_by_value, reason = "Used directly as the adapter passed to Result::map_err")]
fn write_failure(error: io::Error) -> Failure {
    Failure::new("config.write_failed", error.to_string())
}

fn conflict() -> Failure {
    Failure::new(
        "owned_revision_conflict",
        "the live configuration changed outside the guarded revision",
    )
}

#[expect(clippy::too_many_lines, reason = "Keep validation, guarded publication, reload, and recovery in order")]
pub(crate) fn apply(system: &impl System, input: &Value) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    let relative = Path::new(&input.path);
    let lock_path = Path::new(&input.lock);
    if !absolute(&input.path)
        || !absolute(&input.lock)
        || relative == lock_path
        || relative.parent() != lock_path.parent()
        || !input.owner.valid()
        || input.owner.mode != "0640"
        || !input.guard.valid()
        || !NAME.is_match(&input.validator_user)
        || !UNIT.is_match(&input.unit)
        || input.unit.starts_with('-')
    {
        return Err(invalid("staged Caddy publication"));
    }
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
    let meta = fs::symlink_metadata(&folder).map_err(write_failure)?;
    if !meta.is_dir() || meta.uid() != ids.uid || meta.mode() & 0o022 != 0 {
        return Err(invalid(
            "configuration parent must be controlled by the file owner",
        ));
    }
    let name = format!(".candidate-{}", sha256(input.path.as_bytes()));
    let candidate_path = parent.join(name);
    if candidate_path == lock_path || candidate_path == relative {
        return Err(invalid("publication path aliases the reserved candidate"));
    }
    let candidate_name = candidate_path
        .to_str()
        .ok_or_else(|| invalid("candidate path"))?;
    let _lock = lock::exclusive(system, &input.lock, lock::WAIT)?;
    let live = Live::read(system, &input.path)?;
    let desired = live.is_desired(digest, ids);
    if !desired && !input.guard.matches(&live.read) {
        return Err(conflict());
    }
    let staged =
        Candidate::create(system.path(candidate_name), &content, ids).map_err(write_failure)?;
    let staged_id = staged.identity().map_err(write_failure)?;
    let validator = Validator::Caddy {
        config: candidate_name.to_owned(),
        user: input.validator_user,
    };
    let argv = validator.argv().ok_or_else(|| invalid("Caddy validator"))?;
    system.run(60, &argv).map_err(|_| {
        Failure::new(
            "config.validate_failed",
            "Caddy did not validate the candidate",
        )
    })?;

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
        File::open(folder)
            .and_then(|directory| directory.sync_all())
            .map_err(write_failure)?;
        Some(staged_id)
    } else {
        live.identity
    };
    drop(staged);

    load(
        system,
        &Unit {
            unit: input.unit,
            load: Load::Reload,
        },
    )
    .map_err(|_| {
        Failure::new(
            "config.load_failed",
            "could not reload the installed configuration",
        )
    })?;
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
