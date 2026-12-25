use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest as _, Sha256};

/// Prefixes the release folders and units, so a second Hub can share a host.
pub(super) const PREFIX_ENV: &str = "ORBIT_NAME_PREFIX";

/// Only these complete triples may be used for a release: the Hub's own `<prefix>-hub`, which is the default, then the
/// `<prefix>-gateway` a host keeps until `scripts/migrate-hub-host.py` moves it, and for its retained releases after.
pub(super) static LAYOUTS: std::sync::LazyLock<[Layout; 2]> = std::sync::LazyLock::new(|| {
    let prefix =
        std::env::var(PREFIX_ENV).unwrap_or_else(|_| orbit_proto::DEFAULT_NAME_PREFIX.to_owned());
    layouts(Path::new("/opt"), &prefix)
});

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Layout {
    pub root: PathBuf,
    pub binary: String,
    pub service: String,
}

impl Layout {
    /// The unit's name without `.service`: `<prefix>-gateway` or `<prefix>-hub`.
    pub fn unit(&self) -> &str {
        self.service
            .strip_suffix(".service")
            .unwrap_or(&self.service)
    }

    pub fn prefix(&self) -> &str {
        self.unit()
            .rsplit_once('-')
            .map_or(self.unit(), |(prefix, _)| prefix)
    }
}

/// The prefix names the folder and the unit. The binary keeps its published name, as the Agent's does.
pub(super) fn layouts(base: &Path, prefix: &str) -> [Layout; 2] {
    ["hub", "gateway"].map(|name| Layout {
        root: base.join(format!("{prefix}-{name}")),
        binary: format!("bin/orbit-{name}"),
        service: format!("{prefix}-{name}.service"),
    })
}

/// The `<prefix>-gateway` layout. A swap plan that names no layout was written for it.
pub(super) fn legacy(layouts: &[Layout; 2]) -> &Layout {
    &layouts[1]
}

/// The layout whose `<version>/<binary>` is the running `exe`. A Hub that runs outside both roots
/// (a development runtime) gets the default, which [`super::Settings::current`] refuses to release from.
pub(super) fn running<'a>(layouts: &'a [Layout; 2], exe: &Path) -> &'a Layout {
    layouts
        .iter()
        .find(|layout| {
            let root = layout.root.canonicalize();
            let Ok(path) = exe.strip_prefix(root.as_ref().unwrap_or(&layout.root)) else {
                return false;
            };
            let mut path = path.components();
            path.next().is_some() && path.as_path() == Path::new(&layout.binary)
        })
        .unwrap_or(&layouts[0])
}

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

pub(super) fn binary(layout: &Layout, commit: &str) -> PathBuf {
    layout.root.join(release_id(commit)).join(&layout.binary)
}

pub(super) fn read_version(layout: &Layout, version: &str) -> Result<Version> {
    let root = &layout.root;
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
        dir.join(&layout.binary).symlink_metadata()?.is_file(),
        "missing Hub binary"
    );
    Ok(manifest)
}

pub(super) fn current(layout: &Layout) -> Result<Version> {
    let root = &layout.root;
    let link = fs::read_link(root.join("current"))?;
    read_version(
        layout,
        link.to_str().context("invalid current release link")?,
    )
}

fn digest(file: &Path) -> Result<String> {
    let mut sha = Sha256::new();
    io::copy(&mut File::open(file)?, &mut sha)?;
    Ok(format!("{:x}", sha.finalize()))
}

pub(super) fn verify(file: &Path, expected: &str) -> Result<()> {
    ensure!(
        is_hex(expected, 64) && digest(file)? == expected,
        "Hub binary SHA-256 does not match the release checksum"
    );
    Ok(())
}

enum Local {
    Staged(PathBuf, String),
    Retained,
}

/// Inspect the same sources for admission and preparation. Only preparation installs files.
fn local(layout: &Layout, commit: &str) -> io::Result<Option<Local>> {
    let root = &layout.root;
    let source = root.join("artifacts").join(commit);
    let file = source.join(layout.binary.trim_start_matches("bin/"));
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

/// A staged pair or retained version selects its own layout. A download still
/// uses the serving layout. Never resolve two local copies by search order.
pub(super) fn select<'a>(layouts: &'a [Layout], commit: &str) -> Result<Option<&'a Layout>> {
    let mut selected = None;
    for layout in layouts {
        if local(layout, commit)?.is_some() {
            ensure!(selected.is_none(), "conflicting Gateway release layouts");
            selected = Some(layout);
        }
    }
    Ok(selected)
}

/// Use a manually staged artifact or an already installed version, when present.
pub(super) fn stage_local(layout: &Layout, commit: &str) -> Result<bool> {
    match local(layout, commit)? {
        None => return Ok(false),
        Some(Local::Staged(file, expected)) => {
            stage(layout, commit, &file, expected.trim())?;
            return Ok(true);
        }
        Some(Local::Retained) => {}
    }
    let version = read_version(layout, release_id(commit))?;
    ensure!(
        version.commit == commit,
        "release version already holds another artifact"
    );
    verify(&binary(layout, commit), &version.sha256)?;
    Ok(true)
}

/// Installs only a completely staged and verified version. A commit cannot be replaced with other bytes.
pub(super) fn stage(layout: &Layout, commit: &str, source: &Path, expected: &str) -> Result<()> {
    let root = &layout.root;
    let dest = root.join(release_id(commit));
    if dest.symlink_metadata().is_ok() {
        let version = read_version(layout, release_id(commit))?;
        ensure!(
            version.commit == commit && version.sha256 == expected,
            "release version already holds another artifact"
        );
        return verify(&dest.join(&layout.binary), expected);
    }

    let stage = tempfile::tempdir_in(root)?;
    let target = stage.path().join(&layout.binary);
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
    layout: &Layout,
    pinned: [&str; 2],
    verified: &[String],
    keep: usize,
) -> Result<()> {
    let root = &layout.root;
    let mut versions = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(version) = name.to_str().filter(|version| is_hex(version, 12)) else {
            continue;
        };
        if entry.file_type()?.is_dir() && read_version(layout, version).is_ok() {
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
        fs::write(path.join("orbit-hub"), data).unwrap();
        fs::write(path.join("sha256"), format!("{SHA256_ABC}\n")).unwrap();
    }

    #[test]
    fn only_a_matching_sha256_installs_an_immutable_version() {
        let dir = tempfile::tempdir().unwrap();
        let [layout, _] = layouts(dir.path(), "orbit");
        let root = &layout.root;
        let needs_download = |commit| {
            select(std::slice::from_ref(&layout), commit)
                .unwrap()
                .is_none()
        };
        let commit = "a".repeat(40);
        assert!(needs_download(&commit));
        artifact(root, &commit, b"wrong");
        assert!(!needs_download(&commit));
        assert!(!binary(&layout, &commit).exists());
        assert!(
            stage_local(&layout, &commit)
                .unwrap_err()
                .to_string()
                .contains("SHA-256")
        );
        assert!(!binary(&layout, &commit).exists());

        artifact(root, &commit, b"abc");
        stage_local(&layout, &commit).unwrap();
        assert_eq!(digest(&binary(&layout, &commit)).unwrap(), SHA256_ABC);
        let source = root.join("artifacts").join(&commit);
        fs::write(source.join("sha256"), "3".repeat(64)).unwrap();
        assert!(stage_local(&layout, &commit).is_err());
        fs::remove_dir_all(source).unwrap();
        assert!(!needs_download(&commit));
        assert!(stage_local(&layout, &commit).unwrap());
        assert_eq!(digest(&binary(&layout, &commit)).unwrap(), SHA256_ABC);
    }

    #[test]
    fn the_running_binary_selects_its_prefixed_layout() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        for prefix in ["orbit", "orbit-alt"] {
            let layouts = layouts(&base, prefix);
            for (layout, name) in layouts.iter().zip(["hub", "gateway"]) {
                assert_eq!(layout.root, base.join(format!("{prefix}-{name}")));
                assert_eq!(layout.service, format!("{prefix}-{name}.service"));
                assert_eq!(layout.unit(), format!("{prefix}-{name}"));
                assert_eq!(layout.prefix(), prefix);
                let exe = binary(layout, &"a".repeat(40));
                assert_eq!(exe.file_name().unwrap(), &*format!("orbit-{name}"));
                assert_eq!(running(&layouts, &exe), layout);
            }
            assert_eq!(legacy(&layouts).unit(), format!("{prefix}-gateway"));
            for other in ["runtime/current/bin/orbit-hub", "orbit-hub/bin/orbit-hub"] {
                assert_eq!(running(&layouts, &base.join(other)), &layouts[0]);
            }
        }
    }

    /// `current_release` of the release automation status is this id of the selected release.
    #[test]
    fn the_current_release_names_the_selected_version_through_a_switch_and_its_restoration() {
        let dir = tempfile::tempdir().unwrap();
        let [layout, _] = layouts(dir.path(), "orbit");
        let root = &layout.root;
        fs::create_dir_all(root).unwrap();
        assert!(current(&layout).is_err(), "no release is selected yet");
        let [old, new] = ['a', 'b'].map(|c| c.to_string().repeat(40));
        for commit in [&old, &new] {
            artifact(root, commit, b"abc");
            stage_local(&layout, commit).unwrap();
        }
        for selected in [&old, &new, &old] {
            flip(root, selected).unwrap();
            let version = current(&layout).unwrap();
            assert_eq!(&version.commit, selected);
            assert_eq!(release_id(&version.commit), &selected[..12]);
            assert_eq!(version.sha256, SHA256_ABC);
        }
    }

    #[test]
    fn retention_protects_the_current_and_previous_releases_and_counts_only_kept_versions() {
        let dir = tempfile::tempdir().unwrap();
        let [layout, _] = layouts(dir.path(), "orbit");
        let root = &layout.root;
        let [a, b, c, d] = ['a', 'b', 'c', 'd'].map(|c| c.to_string().repeat(40));
        for commit in [&a, &b, &c, &d] {
            artifact(root, commit, b"abc");
            stage_local(&layout, commit).unwrap();
        }
        flip(root, &a).unwrap();
        let missing = "e".repeat(40);
        prune(&layout, [&a, &b], &[missing, d.clone(), c.clone()], 3).unwrap();
        assert_eq!(current(&layout).unwrap().commit, a);
        assert!(binary(&layout, &b).exists());
        assert!(binary(&layout, &d).exists());
        assert!(!binary(&layout, &c).exists());
        assert!(root.join("artifacts").is_dir());
    }
}
