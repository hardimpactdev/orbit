//! The agent's own folder (README.md, "The agent folder"), next to the runtime folders and apart
//! from them, as Orbit keeps `/opt/orbit-agent` next to `/opt/orbit-agent`:
//!
//! ```text
//! <root>/<version>/bin/orbit-agent   one version per folder
//! <root>/current -> <version>        the version in use
//! ```
//!
//! A new version goes next to the old one, then `current` flips to it, as Orbit's
//! `instance-folder.yml` does.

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

/// Points `current` at a complete agent version with one rename.
pub fn flip(root: &Path, version: &str) -> io::Result<()> {
    if !valid_version(version) {
        return Err(io::Error::other("invalid agent version"));
    }
    let binary = fs::symlink_metadata(agent(root, version))?;
    if !binary.is_file() || binary.permissions().mode() & 0o111 == 0 {
        return Err(io::Error::other("agent version has no usable binary"));
    }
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

/// Builds `<root>/<version>` from `binary` (moved, mode 0755) as its agent and `markers` as files.
/// The folder is built under a staging name and renamed last, so a version that exists is
/// complete. A `<version>` that exists already is replaced; the caller never builds the version
/// `current` points at.
pub fn build(
    root: &Path,
    version: &str,
    binary: &Path,
    markers: &[(&str, &str)],
) -> io::Result<()> {
    let stage = root.join(format!(".{version}.stage"));
    remove_tree(&stage)?;
    let result = (|| {
        fs::create_dir_all(stage.join("bin"))?;
        let agent = stage.join(AGENT);
        fs::rename(binary, &agent)?;
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o755))?;
        fs::File::open(&agent)?.sync_all()?;
        for (name, value) in markers {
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

fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let root = Path::new("/opt/orbit-agent");
        assert_eq!(
            version_of(root, Path::new("/opt/orbit-agent/v7/bin/orbit-agent")),
            Some("v7".into())
        );
        for other in [
            "/usr/local/bin/orbit-agent",
            "/opt/orbit-agent/current/bin/orbit-agent",
            "/opt/orbit-agent/v7/orbit-agent",
            "/opt/orbit-agent/v7/bin/other",
            "/opt/orbit-agent-x/v7/bin/orbit-agent",
        ] {
            assert_eq!(version_of(root, Path::new(other)), None, "{other}");
        }
    }

    #[test]
    fn a_new_version_holds_its_own_agent_and_markers_and_does_not_flip() {
        let root = root();
        fs::create_dir_all(root.join("v1/bin")).unwrap();
        fs::write(root.join("v1").join(AGENT), "old agent").unwrap();
        fs::set_permissions(agent(&root, "v1"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("v1/.orbit-sha256"), "v1sha\n").unwrap();
        flip(&root, "v1").unwrap();

        let download = root.join(".v2.download");
        fs::write(&download, "new agent").unwrap();
        build(&root, "v2", &download, &[(".orbit-sha256", "abc")]).unwrap();

        let new = root.join("v2");
        assert_eq!(fs::read_to_string(new.join(AGENT)).unwrap(), "new agent");
        assert_eq!(
            fs::read_to_string(root.join("v1").join(AGENT)).unwrap(),
            "old agent"
        );
        assert_eq!(
            fs::metadata(new.join(AGENT)).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let mut names: Vec<_> = fs::read_dir(&new)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [".orbit-sha256", "bin"]);
        assert_eq!(marker(&root, "v2", ".orbit-sha256").as_deref(), Some("abc"));
        assert_eq!(
            marker(&root, "v1", ".orbit-sha256").as_deref(),
            Some("v1sha")
        );
        assert!(!download.exists());
        assert!(!root.join(".v2.stage").exists());
        assert_eq!(current(&root).unwrap().as_deref(), Some("v1"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_version_that_exists_and_is_not_current_is_built_again() {
        let root = root();
        fs::create_dir_all(root.join("v2/bin")).unwrap();
        fs::write(root.join("v2").join(AGENT), "broken").unwrap();
        fs::write(root.join("v2/stale"), "stale").unwrap();
        let download = root.join(".v2.download");
        fs::write(&download, "v2").unwrap();
        build(&root, "v2", &download, &[]).unwrap();
        assert_eq!(
            fs::read_to_string(root.join("v2").join(AGENT)).unwrap(),
            "v2"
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
    fn flip_requires_a_usable_target_and_keeps_the_live_agent_on_failure() {
        let root = root();
        for version in ["v1", "v2"] {
            let download = root.join(".download");
            fs::write(&download, version).unwrap();
            build(&root, version, &download, &[]).unwrap();
        }
        flip(&root, "v1").unwrap();
        flip(&root, "v2").unwrap();
        fs::remove_file(agent(&root, "v1")).unwrap();

        assert!(flip(&root, "v1").is_err());
        assert_eq!(current(&root).unwrap().as_deref(), Some("v2"));
        assert_eq!(
            fs::read_to_string(root.join("current").join(AGENT)).unwrap(),
            "v2"
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 3);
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
