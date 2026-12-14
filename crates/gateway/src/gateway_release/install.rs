use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};

pub(super) const BINARY: &str = "bin/orbit-gateway";
const MANIFEST: &str = "release.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Version {
    pub commit: String,
    pub sha256: String,
}

pub(crate) fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(crate) fn release_id(commit: &str) -> &str {
    &commit[..12] // Commits are checked on admission, when reading manifests and when loading the swap plan.
}

pub(super) fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    orbit_atomic_file::Publish::new(0o600).write(path, &body)?;
    Ok(())
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(contents) => Ok(Some(serde_json::from_slice(&contents)?)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub(super) fn binary(root: &Path, commit: &str) -> PathBuf {
    root.join(release_id(commit)).join(BINARY)
}

pub(crate) fn read_version(root: &Path, version: &str) -> Result<Version> {
    ensure!(is_hex(version, 12), "invalid release version");
    let dir = root.join(version);
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "invalid release directory"
    );
    let manifest: Version = read_json(&dir.join(MANIFEST))?.context("missing release manifest")?;
    ensure!(
        is_hex(&manifest.commit, 40)
            && release_id(&manifest.commit) == version
            && is_hex(&manifest.sha256, 64),
        "invalid release manifest"
    );
    ensure!(
        dir.join(BINARY).symlink_metadata()?.is_file(),
        "missing Gateway binary"
    );
    Ok(manifest)
}

pub(super) fn current(root: &Path) -> Result<Version> {
    let link = fs::read_link(root.join("current"))?;
    read_version(root, link.to_str().context("invalid current release link")?)
}

fn digest(file: &Path) -> Result<String> {
    let mut sha = Sha256::new();
    io::copy(&mut File::open(file)?, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

pub(super) fn verify(file: &Path, expected: &str) -> Result<()> {
    ensure!(
        is_hex(expected, 64) && digest(file)? == expected,
        "Gateway binary SHA-256 does not match the release checksum"
    );
    Ok(())
}

enum Local {
    Staged(PathBuf, String),
    Retained,
}

/// Inspect the same sources for admission and preparation. Only preparation installs files.
fn local(root: &Path, commit: &str) -> io::Result<Option<Local>> {
    let source = root.join("artifacts").join(commit);
    let file = source.join("orbit-gateway");
    match fs::read_to_string(source.join("sha256")) {
        Ok(expected) if file.try_exists()? => return Ok(Some(Local::Staged(file, expected))),
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    Ok(root
        .join(release_id(commit))
        .try_exists()?
        .then_some(Local::Retained))
}

pub(super) fn needs_download(root: &Path, commit: &str) -> bool {
    // Local read errors, collisions and corrupt artifacts remain release preparation failures.
    matches!(local(root, commit), Ok(None))
}

/// Use a manually staged artifact or an already installed version, when present.
pub(super) fn stage_local(root: &Path, commit: &str) -> Result<bool> {
    match local(root, commit)? {
        None => return Ok(false),
        Some(Local::Staged(file, expected)) => {
            stage(root, commit, &file, expected.trim())?;
            return Ok(true);
        }
        Some(Local::Retained) => {}
    }
    let dest = root.join(release_id(commit));
    let version = read_version(root, release_id(commit))?;
    ensure!(
        version.commit == commit,
        "release version already holds another artifact"
    );
    verify(&dest.join(BINARY), &version.sha256)?;
    Ok(true)
}

/// Installs only a completely staged and verified version. A commit cannot be replaced with other bytes.
pub(super) fn stage(root: &Path, commit: &str, source: &Path, expected: &str) -> Result<()> {
    let dest = root.join(release_id(commit));
    if dest.symlink_metadata().is_ok() {
        let version = read_version(root, release_id(commit))?;
        ensure!(
            version.commit == commit && version.sha256 == expected,
            "release version already holds another artifact"
        );
        return verify(&dest.join(BINARY), expected);
    }

    let stage = tempfile::tempdir_in(root)?;
    let target = stage.path().join(BINARY);
    let bin_dir = target.parent().context("missing binary directory")?;
    fs::create_dir(bin_dir)?;
    fs::copy(source, &target)?;
    verify(&target, expected)?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
    File::open(&target)?.sync_all()?;
    File::open(bin_dir)?.sync_all()?;
    write_json(
        &stage.path().join(MANIFEST),
        &Version {
            commit: commit.into(),
            sha256: expected.into(),
        },
    )?;
    fs::rename(stage.path(), dest)?;
    File::open(root)?.sync_all()?;
    Ok(())
}

/// The relative link and destination live on the same filesystem.
pub(super) fn flip(root: &Path, commit: &str) -> Result<()> {
    let stage = tempfile::tempdir_in(root)?;
    let staged = stage.path().join("current");
    symlink(release_id(commit), &staged)?;
    fs::rename(staged, root.join("current"))?;
    File::open(root)?.sync_all()?;
    Ok(())
}

/// Keeps active and rollback versions first, then the most recently verified versions that remain on disk.
pub(super) fn prune(
    root: &Path,
    pinned: [&str; 2],
    verified: &[String],
    keep: usize,
) -> Result<()> {
    let mut versions = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(version) = name.to_str().filter(|version| is_hex(version, 12)) else {
            continue;
        };
        if entry.file_type()?.is_dir() && read_version(root, version).is_ok() {
            versions.push((version.to_owned(), entry.metadata()?.modified()?));
        }
    }
    versions.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let installed: BTreeSet<&str> = versions.iter().map(|(name, _)| name.as_str()).collect();
    let mut retained: BTreeSet<&str> = pinned.into_iter().map(release_id).collect();
    for version in verified
        .iter()
        .map(String::as_str)
        .map(release_id)
        .chain(versions.iter().map(|(name, _)| name.as_str()))
        .filter(|version| installed.contains(version))
    {
        if retained.len() >= keep {
            break;
        }
        retained.insert(version);
    }
    for (name, _) in &versions {
        if !retained.contains(name.as_str()) {
            fs::remove_dir_all(root.join(name))?;
        }
    }
    File::open(root)?.sync_all()?;
    Ok(())
}

pub(super) fn write_secret(path: &Path, value: &str) -> Result<()> {
    let mut file =
        tempfile::NamedTempFile::new_in(path.parent().context("missing backup directory")?)?;
    writeln!(file, "{value}")?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn artifact(root: &Path, commit: &str, data: &[u8]) {
        let path = root.join("artifacts").join(commit);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("orbit-gateway"), data).unwrap();
        fs::write(path.join("sha256"), format!("{SHA256_ABC}\n")).unwrap();
    }

    #[test]
    fn only_a_matching_sha256_installs_an_immutable_version() {
        let root = tempfile::tempdir().unwrap();
        let commit = "a".repeat(40);
        assert!(needs_download(root.path(), &commit));
        artifact(root.path(), &commit, b"wrong");
        assert!(!needs_download(root.path(), &commit));
        assert!(!binary(root.path(), &commit).exists());
        assert!(
            stage_local(root.path(), &commit)
                .unwrap_err()
                .to_string()
                .contains("SHA-256")
        );
        assert!(!binary(root.path(), &commit).exists());

        artifact(root.path(), &commit, b"abc");
        stage_local(root.path(), &commit).unwrap();
        assert_eq!(digest(&binary(root.path(), &commit)).unwrap(), SHA256_ABC);
        let source = root.path().join("artifacts").join(&commit);
        fs::write(source.join("sha256"), "3".repeat(64)).unwrap();
        assert!(stage_local(root.path(), &commit).is_err());
        fs::remove_dir_all(source).unwrap();
        assert!(!needs_download(root.path(), &commit));
        assert!(stage_local(root.path(), &commit).unwrap());
        assert_eq!(digest(&binary(root.path(), &commit)).unwrap(), SHA256_ABC);
    }

    #[test]
    fn retention_protects_the_current_and_previous_releases_and_counts_only_kept_versions() {
        let root = tempfile::tempdir().unwrap();
        let [a, b, c, d] = ['a', 'b', 'c', 'd'].map(|c| c.to_string().repeat(40));
        for commit in [&a, &b, &c, &d] {
            artifact(root.path(), commit, b"abc");
            stage_local(root.path(), commit).unwrap();
        }
        flip(root.path(), &a).unwrap();
        let missing = "e".repeat(40);
        prune(root.path(), [&a, &b], &[missing, d.clone(), c.clone()], 3).unwrap();
        assert_eq!(current(root.path()).unwrap().commit, a);
        assert!(binary(root.path(), &b).exists());
        assert!(binary(root.path(), &d).exists());
        assert!(!binary(root.path(), &c).exists());
        assert!(root.path().join("artifacts").is_dir());
    }
}
