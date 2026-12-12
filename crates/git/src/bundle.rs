//! `git.bundle.ensure`: one bundle file of one ref, written on the Node from a local or guest repository.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{commit, full_ref, invalid, path, require_repository, resolve, Failure, NodeSystem};

const CODE: &str = "git.bundle_failed";
/// How many commits the bundle may assume the receiver holds.
const EXCLUDE: usize = 16;
const MAX_GUEST_BYTES: usize = 16 * 1024 * 1024;

/// A bundle from one ref to a private file on the node.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleInput {
    repository: String,
    /// The full ref the bundle carries.
    #[serde(rename = "ref")]
    reference: String,
    /// Commits the receiver holds: the bundle leaves out what they reach. One the repository lacks is dropped.
    #[serde(default)]
    exclude: Vec<String>,
    /// The bundle file.
    path: String,
    /// Its permission bits, as four octal digits such as `0644`.
    mode: String,
    #[serde(default, deserialize_with = "crate::given")]
    guest: Option<GuestExport>,
}

impl BundleInput {
    /// Bundle `reference` from `repository` into `target` with mode 0600.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` for invalid paths or a ref outside `refs/`.
    pub fn new(repository: &str, reference: &str, target: &str) -> Result<Self, Failure> {
        path(repository, "repository")?;
        path(target, "path")?;
        full_ref(reference)?;
        Ok(Self {
            repository: repository.into(),
            reference: reference.into(),
            path: target.into(),
            mode: "0600".into(),
            exclude: Vec::new(),
            guest: None,
        })
    }

    /// Excludes commits the receiving repository already holds.
    ///
    /// # Errors
    ///
    /// Returns `git.input_invalid` when a commit ID is invalid.
    pub fn excluding(mut self, commits: Vec<String>) -> Result<Self, Failure> {
        for value in &commits {
            commit(value)?;
        }
        self.exclude = commits;
        Ok(self)
    }

    /// Exports a guest branch only while it names the expected commit.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid path, branch or commit.
    pub fn from_guest(
        repository: &str,
        branch: &str,
        target: &str,
        at: crate::At,
        expected_head: &str,
    ) -> Result<Self, Failure> {
        crate::branch(branch)?;
        commit(expected_head)?;
        let mut input = Self::new(repository, &format!("refs/heads/{branch}"), target)?;
        input.guest = Some(GuestExport {
            at,
            expected_head: expected_head.to_owned(),
            max_bytes: MAX_GUEST_BYTES,
            budget_ms: 10_000,
        });
        Ok(input)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestExport {
    at: crate::At,
    expected_head: String,
    max_bytes: usize,
    budget_ms: u64,
}

/// What a bundle ensure answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bundled {
    /// The bundle file.
    pub path: String,
    /// The SHA-256 of its bytes.
    pub sha256: String,
    /// Its size.
    pub bytes: u64,
    /// The refs it carries, each with its commit, in the bundle's order.
    pub heads: Vec<Head>,
    /// The commits a receiver must hold to read it.
    pub prerequisites: Vec<String>,
    /// 0 when the file already held these bytes, else 1.
    pub changes: u32,
}

/// One ref a bundle carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Head {
    /// The full ref name.
    #[serde(rename = "ref")]
    pub reference: String,
    /// The commit it names.
    pub commit: String,
}

/// Writes the bundle of `ref` minus what `exclude` reaches. It is written into a private folder in the target's own folder,
/// verified with `git bundle verify` against the repository, and renamed over the target only when its bytes differ; an equal
/// file answers 0 changes, takes the exact mode, and the new one is removed.
///
/// # Errors
///
/// `git.input_invalid`, `git.repository_missing`, `git.repository_refused`, `git.ref_symbolic`, `git.ref_missing` or
/// `git.bundle_failed`.
#[expect(
    clippy::too_many_lines,
    reason = "Keep validation, execution, and settlement of this primitive together"
)]
pub fn bundle_ensure(system: &NodeSystem, input: &BundleInput) -> Result<Bundled, Failure> {
    let repository = path(&input.repository, "repository")?;
    let reference = full_ref(&input.reference)?;
    if input.exclude.len() > EXCLUDE {
        return Err(invalid("exclude names more than 16 commits"));
    }
    let exclude = input
        .exclude
        .iter()
        .map(|value| commit(value))
        .collect::<Result<Vec<_>, _>>()?;
    let target = path(&input.path, "path")?;
    let mode = mode(&input.mode)?;
    let guest = input.guest.as_ref();
    let expected_head = guest
        .map(|source| commit(&source.expected_head))
        .transpose()?;
    if guest
        .is_some_and(|source| !(1..=MAX_GUEST_BYTES).contains(&source.max_bytes) || mode != 0o600)
    {
        return Err(invalid("guest export requires bounded bytes and mode 0600"));
    }
    let at = guest.map(|source| &source.at);
    crate::trustable(at, &repository)?;
    let system = &system.targeted(at, guest.map(|source| source.budget_ms))?;
    if system.probe(CODE, &repository)?.0 == crate::Entry::Missing {
        return Err(Failure::new(
            "git.repository_missing",
            repository.display().to_string(),
        ));
    }
    require_repository(system, CODE, &repository, crate::Kind::Root)?;
    let resolved = resolve(system, CODE, &repository, reference)?;
    if resolved.is_none() {
        return Err(Failure::new(
            "git.ref_missing",
            format!("{reference} names no object"),
        ));
    }
    if expected_head.is_some_and(|expected| resolved.as_deref() != Some(expected)) {
        return Err(Failure::new(
            "git.bundle_head_mismatch",
            "the ref moved before export",
        ));
    }
    let mut kept = Vec::new();
    for excluded in exclude {
        let probe = format!("{excluded}^{{commit}}");
        let ran = system.git(
            crate::LOCAL_SECONDS,
            &repository,
            &["cat-file", "-e", "--end-of-options", &probe],
        )?;
        if ran.code == Some(0) {
            kept.push(format!("^{excluded}"));
        }
    }
    let temporary = Temporary::beside(&target)?;
    let name = temporary.file().display().to_string();
    let output = if guest.is_some() { "-" } else { &name };
    let mut args = vec!["bundle", "create", "--quiet", "--", output, reference];
    if guest.is_some() {
        args.insert(0, "--no-replace-objects");
    }
    args.extend(kept.iter().map(String::as_str));
    let bytes = if let Some(source) = guest {
        // Git emits the pack as bytes inside the guest. The executor alone owns the staged Node file.
        let bytes = system
            .capped(source.max_bytes)
            .bytes(CODE, &repository, &args)?;
        std::fs::write(temporary.file(), &bytes)
            .map_err(|error| Failure::new(CODE, error.to_string()))?;
        bytes
    } else {
        system.text(CODE, &repository, &args)?;
        system.text(
            CODE,
            &repository,
            &["bundle", "verify", "--quiet", "--", &name],
        )?;
        std::fs::read(temporary.file()).map_err(|error| Failure::new(CODE, error.to_string()))?
    };
    let (heads, prerequisites) = header(&bytes)?;
    if !heads.iter().any(|head| {
        head.reference == reference && expected_head.is_none_or(|expected| head.commit == expected)
    }) {
        return Err(Failure::new(CODE, "the bundle does not carry the ref"));
    }
    if let Some(expected) = expected_head {
        system.within_budget()?;
        if resolve(system, CODE, &repository, reference)?.as_deref() != Some(expected) {
            return Err(Failure::new(
                "git.bundle_head_mismatch",
                "the ref moved during export",
            ));
        }
    }
    let sha256 = digest(&bytes);
    let held = match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.is_file() => {
            std::fs::read(&target).is_ok_and(|old| digest(&old) == sha256)
        }
        Ok(_) => {
            return Err(Failure::new(
                CODE,
                "path holds something that is no plain file",
            ))
        }
        Err(_) => false,
    };
    // `changes` counts bytes: a file that already holds them answers 0, even when only its mode had to be set.
    let changes = if held {
        set_mode(&target, mode)?;
        0
    } else {
        set_mode(&temporary.file(), mode)?;
        std::fs::rename(temporary.file(), &target)
            .map_err(|error| Failure::new(CODE, error.to_string()))?;
        1
    };
    Ok(Bundled {
        path: input.path.clone(),
        sha256,
        bytes: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        heads,
        prerequisites,
        changes,
    })
}

/// Permission bits as four octal digits, at most `0777`.
fn mode(value: &str) -> Result<u32, Failure> {
    if value.len() == 4
        && value.starts_with('0')
        && value.bytes().all(|byte| matches!(byte, b'0'..=b'7'))
    {
        u32::from_str_radix(value, 8).map_err(|_| invalid("mode"))
    } else {
        Err(invalid("mode is not four octal digits up to 0777"))
    }
}

/// Sets the file's mode to exactly `mode`: every other bit, setuid, setgid and sticky included, is cleared.
fn set_mode(file: &Path, mode: u32) -> Result<(), Failure> {
    let held = std::fs::symlink_metadata(file)
        .map_err(|error| Failure::new(CODE, error.to_string()))?
        .permissions()
        .mode()
        & 0o7777;
    if held != mode {
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode))
            .map_err(|error| Failure::new(CODE, error.to_string()))?;
    }
    Ok(())
}

/// The heads and prerequisites a bundle's header names (`# v2 git bundle` or `# v3 git bundle` with capabilities). The
/// header is read as bytes: only the object ids and the ref names are decoded, never a prerequisite's subject. It reads
/// no object, so a caller may check a bundle it did not write, such as one copied out of a guest, without unpacking it.
///
/// # Errors
///
/// `git.bundle_failed` when the bytes hold no readable header.
pub fn header(bytes: &[u8]) -> Result<(Vec<Head>, Vec<String>), Failure> {
    let unreadable = || Failure::new(CODE, "the bundle has no readable header");
    let end = bytes
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .ok_or_else(unreadable)?;
    let mut lines = bytes[..end].split(|byte| *byte == b'\n');
    if !matches!(lines.next(), Some(b"# v2 git bundle" | b"# v3 git bundle")) {
        return Err(unreadable());
    }
    let object = |field: &[u8]| {
        std::str::from_utf8(field)
            .ok()
            .and_then(|text| commit(text).ok())
            .map(str::to_owned)
            .ok_or_else(unreadable)
    };
    let (mut heads, mut prerequisites) = (Vec::new(), Vec::new());
    for line in lines {
        if line.starts_with(b"@") {
            continue;
        }
        if let Some(rest) = line.strip_prefix(b"-") {
            prerequisites.push(object(
                rest.split(|byte| *byte == b' ').next().unwrap_or_default(),
            )?);
        } else {
            let at = line
                .iter()
                .position(|byte| *byte == b' ')
                .ok_or_else(unreadable)?;
            heads.push(Head {
                reference: String::from_utf8(line[at + 1..].to_vec()).map_err(|_| unreadable())?,
                commit: object(&line[..at])?,
            });
        }
    }
    Ok((heads, prerequisites))
}

fn digest(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            let _ = std::fmt::Write::write_fmt(&mut hex, format_args!("{byte:02x}"));
            hex
        })
}

/// A private folder (mode 0700) in the target's folder that holds the new bundle, so its bytes are never readable through
/// another user's path from Git's first write on; removed with what it holds when dropped.
struct Temporary(PathBuf);

impl Temporary {
    fn beside(target: &Path) -> Result<Self, Failure> {
        use std::os::unix::fs::DirBuilderExt as _;
        let folder = target
            .parent()
            .ok_or_else(|| invalid("path has no folder"))?;
        let name = target
            .file_name()
            .ok_or_else(|| invalid("path has no file name"))?
            .to_string_lossy();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |at| at.as_nanos());
        let staging = folder.join(format!(".{name}.{}-{nanos}.tmp", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(|error| Failure::new(CODE, format!("staging: {error}")))?;
        Ok(Self(staging))
    }

    fn file(&self) -> PathBuf {
        self.0.join("bundle")
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.file());
        let _ = std::fs::remove_file(self.0.join("bundle.lock"));
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// Whether HEAD is attached to the named branch at the expected commit.
///
/// # Errors
///
/// Returns an error if the repository cannot be read or an operand is invalid.
pub fn verify_checkout(
    system: &NodeSystem,
    repository: &str,
    guest: Option<&crate::At>,
    name: &str,
    expected: &str,
) -> Result<bool, Failure> {
    let repository = path(repository, "repository")?;
    crate::branch(name)?;
    commit(expected)?;
    let system = system.targeted(guest, Some(10_000))?;
    require_repository(&system, CODE, &repository, crate::Kind::WorkTree)?;
    if crate::head_branch(&system, CODE, &repository)?.as_deref() != Some(name) {
        return Ok(false);
    }
    let head = system.text(
        CODE,
        &repository,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "HEAD^{commit}",
        ],
    )?;
    Ok(head.trim() == expected)
}
