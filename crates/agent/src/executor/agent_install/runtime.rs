//! The runtime folder the agent runs from (swamp/README.md, "The runtime folder"):
//!
//! ```text
//! <root>/<version>/bin/orbit-agent   one complete version per folder
//! <root>/current -> <version>        the version in use
//! ```
//!
//! A version is complete: it holds every part `current` holds (the PHP build and Composer on an
//! app-dev node), not only the agent. So a new agent version is built from `current`, with hard
//! links for every other part, and the new binary as its agent. Orbit's `instance-folder.yml` keeps
//! the same rule: a new version next to the old one, then a flip of `current`.

use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};

/// The agent's path inside a version folder.
pub const AGENT: &str = "bin/orbit-agent";
const CURRENT: &str = "current";

/// A version folder name: 1 to 64 characters of `[A-Za-z0-9._+-]`, starting with a letter or
/// digit, and not `current`.
pub fn valid_version(version: &str) -> bool {
    (1..=64).contains(&version.len())
        && version.starts_with(|c: char| c.is_ascii_alphanumeric())
        && version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
        && version != CURRENT
}

/// The version folder `exe` sits in, when `exe` is `<root>/<version>/bin/orbit-agent`.
pub fn version_of(root: &Path, exe: &Path) -> Option<String> {
    let rest = exe.strip_prefix(root).ok()?;
    let parts: Vec<_> = rest.components().collect();
    match parts.as_slice() {
        [
            Component::Normal(version),
            Component::Normal(bin),
            Component::Normal(name),
        ] if *bin == "bin" && *name == "orbit-agent" => {
            let version = version.to_str()?;
            valid_version(version).then(|| version.to_owned())
        }
        _ => None,
    }
}

/// The agent binary of `version`.
pub fn agent(root: &Path, version: &str) -> PathBuf {
    root.join(version).join(AGENT)
}

/// The marker a version folder keeps: `.orbit-version` or `.orbit-sha256` (the release tarball's
/// digest, as the release Tools keep it).
pub fn marker(root: &Path, version: &str, name: &str) -> Option<String> {
    fs::read_to_string(root.join(version).join(name))
        .ok()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The version `current` points at, or `None` when there is no `current`.
pub fn current(root: &Path) -> io::Result<Option<String>> {
    match fs::read_link(root.join(CURRENT)) {
        Ok(target) => Ok(target.to_str().map(str::to_owned)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Points `current` at `version` with one rename, so a reader sees the old or the new version and
/// never a missing link.
pub fn flip(root: &Path, version: &str) -> io::Result<()> {
    let staged = root.join(format!(".{CURRENT}.{}.flip", std::process::id()));
    match fs::remove_file(&staged) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    symlink(version, &staged)?;
    if let Err(e) = fs::rename(&staged, root.join(CURRENT)) {
        let _ = fs::remove_file(&staged);
        return Err(e);
    }
    fs::File::open(root)?.sync_all()
}

/// The SHA-256 of a file, as lowercase hex.
pub fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 1 << 16];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Builds `<root>/<version>` from `current` and `binary`: every entry of `current` except its
/// agent, as hard links, `binary` (moved, mode 0755) as the agent, and `markers` as new files. The
/// folder is built under a staging name and renamed last, so a version that exists is complete. A
/// `<version>` that exists already is replaced; the caller never builds the version `current`
/// points at.
pub fn build(
    root: &Path,
    version: &str,
    binary: &Path,
    markers: &[(&str, &str)],
) -> io::Result<()> {
    let stage = root.join(format!(".{version}.stage"));
    remove_tree(&stage)?;
    let result = (|| {
        fs::create_dir(&stage)?;
        if let Some(from) = current(root)? {
            link_tree(&root.join(from), &stage, Path::new(""))?;
        }
        fs::create_dir_all(stage.join("bin"))?;
        let agent = stage.join(AGENT);
        fs::rename(binary, &agent)?;
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o755))?;
        fs::File::open(&agent)?.sync_all()?;
        for (name, value) in markers {
            // A new file, never a write into a link shared with `current`.
            crate::executor::tools::write_file(
                &stage.join(name),
                format!("{value}\n").as_bytes(),
                0o644,
            )?;
        }
        let target = root.join(version);
        remove_tree(&target)?;
        fs::rename(&stage, &target)?;
        fs::File::open(root)?.sync_all()
    })();
    if result.is_err() {
        let _ = remove_tree(&stage);
    }
    result
}

/// Recreates `from` under `to`: folders with their mode, links as links, files as hard links.
/// The agent is left out; the new version brings its own.
fn link_tree(from: &Path, to: &Path, relative: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from.join(relative))? {
        let entry = entry?;
        let name = relative.join(entry.file_name());
        if name == Path::new(AGENT) {
            continue;
        }
        let meta = fs::symlink_metadata(entry.path())?;
        let target = to.join(&name);
        if meta.file_type().is_symlink() {
            symlink(fs::read_link(entry.path())?, &target)?;
        } else if meta.is_dir() {
            fs::create_dir(&target)?;
            fs::set_permissions(&target, meta.permissions())?;
            link_tree(from, to, &name)?;
        } else {
            fs::hard_link(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt as _;

    fn root() -> PathBuf {
        let root = std::env::temp_dir().join(format!("orbit-runtime-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn version_names() {
        for ok in ["v1", "0.1.0", "ed9bcf9", "2026.12.07+abc", "a_b-c"] {
            assert!(valid_version(ok), "{ok}");
        }
        for bad in [
            "",
            "current",
            ".v1",
            "-v1",
            "a/b",
            "a b",
            "..",
            &"a".repeat(65),
        ] {
            assert!(!valid_version(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_running_version_comes_from_the_binary_path() {
        let root = Path::new("/opt/orbit-runtime");
        assert_eq!(
            version_of(root, Path::new("/opt/orbit-runtime/v7/bin/orbit-agent")),
            Some("v7".into())
        );
        for other in [
            "/usr/local/bin/orbit-agent",
            "/opt/orbit-runtime/current/bin/orbit-agent",
            "/opt/orbit-runtime/v7/orbit-agent",
            "/opt/orbit-runtime/v7/bin/other",
            "/opt/orbit-runtime-x/v7/bin/orbit-agent",
        ] {
            assert_eq!(version_of(root, Path::new(other)), None, "{other}");
        }
    }

    #[test]
    fn a_new_version_keeps_every_other_part_of_current_and_brings_its_own_agent() {
        let root = root();
        let old = root.join("v1");
        fs::create_dir_all(old.join("bin")).unwrap();
        fs::create_dir_all(old.join("php/8.5/bin")).unwrap();
        fs::write(old.join(AGENT), "old agent").unwrap();
        fs::write(old.join("php/8.5/bin/php"), "php").unwrap();
        symlink("../php/8.5/bin/php", old.join("bin/php")).unwrap();
        flip(&root, "v1").unwrap();

        let download = root.join(".v2.download");
        fs::write(&download, "new agent").unwrap();
        build(&root, "v2", &download, &[(".orbit-sha256", "abc")]).unwrap();

        let new = root.join("v2");
        assert_eq!(fs::read_to_string(new.join(AGENT)).unwrap(), "new agent");
        assert_eq!(fs::read_to_string(old.join(AGENT)).unwrap(), "old agent");
        assert_eq!(
            fs::metadata(new.join(AGENT)).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // The PHP build is the same file, not a copy.
        assert_eq!(
            fs::metadata(new.join("php/8.5/bin/php")).unwrap().ino(),
            fs::metadata(old.join("php/8.5/bin/php")).unwrap().ino()
        );
        assert_eq!(
            fs::read_link(new.join("bin/php")).unwrap(),
            Path::new("../php/8.5/bin/php")
        );
        assert!(!download.exists());
        assert!(!root.join(".v2.stage").exists());
        assert_eq!(marker(&root, "v2", ".orbit-sha256").as_deref(), Some("abc"));
        // Building does not flip.
        assert_eq!(current(&root).unwrap().as_deref(), Some("v1"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_version_that_exists_and_is_not_current_is_built_again() {
        let root = root();
        fs::create_dir_all(root.join("v1/bin")).unwrap();
        fs::write(root.join("v1").join(AGENT), "v1").unwrap();
        fs::write(root.join("v1/tool"), "tool v1").unwrap();
        fs::write(root.join("v1/.orbit-sha256"), "v1sha\n").unwrap();
        flip(&root, "v1").unwrap();
        fs::create_dir_all(root.join("v2/bin")).unwrap();
        fs::write(root.join("v2").join(AGENT), "broken").unwrap();
        fs::write(root.join("v2/stale"), "stale").unwrap();

        let download = root.join(".v2.download");
        fs::write(&download, "v2").unwrap();
        build(&root, "v2", &download, &[(".orbit-sha256", "v2sha")]).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("v2").join(AGENT)).unwrap(),
            "v2"
        );
        assert_eq!(fs::read_to_string(root.join("v2/tool")).unwrap(), "tool v1");
        // The marker is a new file; the version in use keeps its own.
        assert_eq!(
            marker(&root, "v2", ".orbit-sha256").as_deref(),
            Some("v2sha")
        );
        assert_eq!(
            marker(&root, "v1", ".orbit-sha256").as_deref(),
            Some("v1sha")
        );
        assert!(!root.join("v2/stale").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_first_version_needs_no_current() {
        let root = root();
        let download = root.join(".v1.download");
        fs::write(&download, "first").unwrap();
        build(&root, "v1", &download, &[]).unwrap();
        assert_eq!(current(&root).unwrap(), None);
        assert_eq!(fs::read_to_string(agent(&root, "v1")).unwrap(), "first");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn flip_replaces_the_link_and_leaves_no_staged_link() {
        let root = root();
        flip(&root, "v1").unwrap();
        flip(&root, "v2").unwrap();
        assert_eq!(current(&root).unwrap().as_deref(), Some("v2"));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn digest_of_a_file() {
        let root = root();
        fs::write(root.join("f"), "abc").unwrap();
        assert_eq!(
            sha256_file(&root.join("f")).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        fs::remove_dir_all(root).unwrap();
    }
}
