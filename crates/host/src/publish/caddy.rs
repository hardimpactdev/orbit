//! Single-file Caddy publication. The live name is never a validation path.
//!
//! Ported from `apps/agent/crates/host/src/caddy_publish.rs` (Orbit, `feat/gateway-rust-migration`). Omega hands the
//! content over in memory (a [`crate::NodeSystem`] blob), names the Caddy binary (an adopted Caddy runs the node's own
//! binary), and reloads through `systemctl`. The symlink guard is left out: Omega's [`crate::file_read`] reads no link
//! revisions, and a Caddyfile Orbit publishes is a plain file.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::fs::{Identity, NOFOLLOW};
use crate::{
    absolute, file_read, invalid, parse, sha256, BlobRef, Failure, Ids, Owner, Read, System,
    DIGEST, NAME,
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
    /// `HOME` for the validation, the Caddy user's home.
    home: String,
    unit: String,
    replace: Replace,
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

/// Publishes one Caddyfile: under `lock`, only when the live file still holds the `guard` revision (or already the new
/// bytes), validated as `validator_user` under a reserved candidate name in the same folder, renamed over the live
/// name, then `unit` reloads and the installed file must still be the validated one. Answers 1 when it promoted the
/// candidate, 0 when the live file already held it and `replace` is `if_different` (the unit reloads either way).
///
/// # Errors
///
/// `host.input_invalid`; `host.content_missing`; the lock's failures; `owned_revision_conflict` when the live file holds
/// neither the guarded revision nor the new bytes, or changes during the publication; `config.write_failed`,
/// `config.validate_failed`, `config.load_failed` or `config.verify_failed`.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, guarded publication, reload, and recovery in order"
)]
pub fn caddy_publish(system: &impl System, input: &Value) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    let relative = Path::new(&input.path);
    let lock_path = Path::new(&input.lock);
    if !absolute(&input.path)
        || !absolute(&input.lock)
        || !absolute(&input.binary)
        || !absolute(&input.home)
        || relative == lock_path
        || relative.parent() != lock_path.parent()
        || !input.owner.valid()
        || input.owner.mode != "0640"
        || !input.guard.valid()
        || !NAME.is_match(&input.validator_user)
        || !unit_name(&input.unit)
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
    let _lock = crate::lock_exclusive(system, &input.lock, crate::LOCK_WAIT)?;
    let live = Live::read(system, &input.path)?;
    let desired = live.is_desired(digest, ids);
    if !desired && !input.guard.matches(&live.read) {
        return Err(conflict());
    }
    let staged =
        Candidate::create(system.path(candidate_name), &content, ids).map_err(write_failure)?;
    let staged_id = staged.identity().map_err(write_failure)?;
    let argv = crate::strings(&[
        "runuser",
        "-u",
        &input.validator_user,
        "--",
        "env",
        &format!("HOME={}", input.home),
        &input.binary,
        "validate",
        "--config",
        candidate_name,
        "--adapter",
        "caddyfile",
    ]);
    system.change(60, &argv).map_err(|detail| {
        Failure::new(
            "config.validate_failed",
            format!("Caddy did not validate the candidate: {detail}"),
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

    system
        .change(60, &crate::strings(&["systemctl", "reload", &input.unit]))
        .map_err(|detail| {
            Failure::new(
                "config.load_failed",
                format!("could not reload the installed configuration: {detail}"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::HashMap;

    /// A scratch root whose commands are recorded; validation fails when the candidate holds `bad`.
    struct Scratch {
        root: tempfile::TempDir,
        blobs: HashMap<String, Vec<u8>>,
        ran: RefCell<Vec<Vec<String>>>,
        uid: u32,
        gid: u32,
    }

    impl Scratch {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            fs::create_dir_all(root.path().join("etc/caddy")).unwrap();
            fs::set_permissions(
                root.path().join("etc/caddy"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            let meta = fs::metadata(root.path()).unwrap();
            Self {
                root,
                blobs: HashMap::new(),
                ran: RefCell::new(Vec::new()),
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

        fn input(&mut self, content: &[u8], guard: &Value) -> Value {
            json!({
                "path": "/etc/caddy/Caddyfile", "lock": "/etc/caddy/.publish.lock",
                "content": self.blob(content), "guard": guard,
                "owner": {"user": "me", "group": "me", "mode": "0640"},
                "validator_user": "caddy", "binary": "/usr/bin/caddy", "home": "/var/lib/caddy",
                "unit": "caddy.service", "replace": "if_different",
            })
        }
    }

    impl System for Scratch {
        fn root(&self) -> &Path {
            self.root.path()
        }
        fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
            self.ran.borrow_mut().push(argv.to_vec());
            if argv.iter().any(|a| a == "validate") {
                let candidate = self.path(&argv[argv.len() - 3]);
                if fs::read(candidate).unwrap().starts_with(b"bad") {
                    return Err("Error: adapting config".into());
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
        input["lock"] = json!("/tmp/x.lock");
        assert_eq!(
            caddy_publish(&s, &input).unwrap_err().code,
            "host.input_invalid"
        );
    }
}
