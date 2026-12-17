//! Shared host Conn Server ("Station") installation under `<runtime_root>/conn-server/<id>`.
//!
//! Layout:
//! - `<runtime_root>/conn-server/<id>/conn-server` (0755 static musl binary)
//! - `<runtime_root>/conn-server/<id>/chrome.json`
//! - `<runtime_root>/conn-server/<id>/sdk-host/index.mjs`
//! - `<runtime_root>/conn-server/<id>/sdk-host/drivers/claude.mjs`
//! - `<runtime_root>/conn-server/<id>/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json`
//! - `<runtime_root>/conn-server/current -> <id>` (atomic relative symlink)
//!
//! `<id>` is either a 40-character lowercase hex Git commit SHA (when pinned via `Settings.station`)
//! or a semver release ID (e.g. `0.7.3`, when falling back to embedded `pins::CONN_SERVER`).
//!
//! Unpacking stages under a sibling hidden directory, validates the single top-level directory and
//! rejects symlinks/path traversal, checks all required files, runs smoke tests (`conn-server
//! --version` and, when host Node is available, `node --check sdk-host/index.mjs`), seals
//! ownership/permissions (`root:root`, `go-w,a+rX`), and publishes atomically via `Staged::publish`.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use orbit_agent_tools::tarball::{self, Compression, Symlinks};
use orbit_command::BoundedCommand;

use super::stage::{self, Existing, Staged};
use crate::executor::roles::{Owned, Settings, Step, fetch, pins};

/// Subdirectory under `<runtime_root>` holding versioned Station releases.
pub const DIR_NAME: &str = "conn-server";
/// Executable filename inside `<runtime_root>/conn-server/<id>/`.
pub const BINARY_NAME: &str = "conn-server";

/// Timeout for Station binary and SDK host smoke checks.
const SMOKE_CHECK_LIMIT: Duration = Duration::from_secs(30);
/// System-only `PATH` used during smoke checks.
const CHECK_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// Maximum entries inspected while detecting the single top-level folder.
const MAX_INSPECT_ENTRIES: usize = 100_000;

/// Files required in every unpacked Station release: `(relative_path, must_be_executable)`.
const REQUIRED_FILES: &[(&str, bool)] = &[
    ("conn-server", true),
    ("chrome.json", false),
    ("sdk-host/index.mjs", false),
    ("sdk-host/drivers/claude.mjs", false),
    (
        "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
        false,
    ),
];

/// Whether `name` is a semver release folder name (`0.7.3`, `1.0.0-rc.1`).
pub(crate) fn is_semver_release(name: &str) -> bool {
    let (core, pre) = match name.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (name, None),
    };
    let run = |part: &str, pred: fn(&u8) -> bool| {
        !part.is_empty() && part.len() <= 32 && part.bytes().all(|b| pred(&b))
    };
    let mut parts = core.split('.');
    let three = (0..3).all(|_| {
        parts
            .next()
            .is_some_and(|part| run(part, u8::is_ascii_digit))
    }) && parts.next().is_none();
    three
        && pre.is_none_or(|pre| {
            pre.split('.')
                .all(|part| run(part, u8::is_ascii_alphanumeric))
        })
}

/// Whether `name` is a valid Station release ID: either a 40-char lowercase hex commit SHA
/// or a semver release ID.
pub(crate) fn is_station_id(name: &str) -> bool {
    orbit_proto::station::is_valid_commit(name) || is_semver_release(name)
}

/// Whether `dir` (`<runtime_root>/conn-server/<id>`) holds a complete unpacked Station release.
/// Never follows symlinks for any required entry.
pub(crate) fn is_installed(dir: &Path) -> bool {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    REQUIRED_FILES.iter().all(|&(rel, executable)| {
        fs::symlink_metadata(dir.join(rel)).is_ok_and(|meta| {
            meta.is_file() && (!executable || meta.permissions().mode() & 0o111 != 0)
        })
    })
}

/// Whether `<root>/conn-server/<id>` is installed and complete.
pub(crate) fn station_installed(root: &Path, id: &str) -> bool {
    stage::plain_name(id) && is_station_id(id) && is_installed(&root.join(DIR_NAME).join(id))
}

/// Resolves the currently active Station under `root`: reads `<root>/conn-server/current`,
/// verifies it points to a sibling release ID whose directory is complete, and returns
/// `(active_id, canonical_binary_path)`.
pub(crate) fn active_station(root: &Path) -> Option<(String, PathBuf)> {
    let station_root = root.join(DIR_NAME);
    let current = station_root.join("current");
    let target = fs::read_link(&current).ok()?;
    let mut components = target.components();
    let id = match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) => name.to_str()?.to_owned(),
        _ => return None,
    };
    if !stage::plain_name(&id) || !is_station_id(&id) {
        return None;
    }
    let dir = station_root.join(&id);
    if !is_installed(&dir) {
        return None;
    }
    let binary = fs::canonicalize(dir.join(BINARY_NAME)).ok()?;
    Some((id, binary))
}

/// Ensures host `<runtime_root>/conn-server/current/conn-server` exists (installing embedded
/// `pins::CONN_SERVER` into `<runtime_root>/conn-server/<version>` on cold start before `app-dev`
/// converge has run) and returns `(active_id, canonical_binary_path)`.
pub(crate) fn ensure_host_station(s: &Settings) -> Result<(String, String), String> {
    let root = super::root(s);
    if let Some((id, binary)) = active_station(Path::new(&root)) {
        return Ok((id, binary.to_string_lossy().into_owned()));
    }
    let _lock = crate::executor::role::lock(s)?;
    if let Some((id, binary)) = active_station(Path::new(&root)) {
        return Ok((id, binary.to_string_lossy().into_owned()));
    }
    let cache_dir = super::cache(s);
    let archive = super::cached(s, pins::CONN_SERVER.sha256);
    let steps = [
        Step::Dir(Owned::root(root.clone(), 0o755)),
        Step::Dir(Owned::root(cache_dir, 0o755)),
        fetch(&pins::CONN_SERVER, archive.clone()),
        Step::RuntimeStation {
            root: root.clone(),
            id: pins::CONN_SERVER_VERSION.into(),
            archive,
        },
        Step::Link {
            path: format!("{root}/{DIR_NAME}/current"),
            target: pins::CONN_SERVER_VERSION.into(),
        },
    ];
    crate::executor::roles::runner::run(&steps)
        .map_err(|e| format!("conn.server_unavailable: {e}"))?;
    let (id, binary) = active_station(Path::new(&root)).ok_or_else(|| {
        format!("conn.server_unavailable: {root}/{DIR_NAME}/current is missing after install")
    })?;
    Ok((id, binary.to_string_lossy().into_owned()))
}

/// Unpacks a Station `.tar.gz` `archive` into `<root>/conn-server/<id>`, validates all required
/// files, smoke-tests `conn-server --version` (and `node --check sdk-host/index.mjs` when host
/// Node is present), seals permissions, and atomically publishes `<root>/conn-server/<id>`.
///
/// Returns `Ok(true)` if the folder was installed/replaced, or `Ok(false)` if already complete.
pub(in crate::executor::roles) fn install(
    root: &Path,
    id: &str,
    archive: &Path,
) -> Result<bool, String> {
    if !stage::plain_name(id) || !is_station_id(id) {
        return Err(format!(
            "Station id {id:?} is not a valid commit SHA or semver"
        ));
    }
    let dir = root.join(DIR_NAME).join(id);
    let io = |what: &str, error: io::Error| format!("Station {id}: {what}: {error}");
    let existing = match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {
            if is_installed(&dir) {
                return Ok(false);
            }
            Existing::Replace
        }
        Ok(_) => {
            return Err(format!("Station {id}: {} is not a folder", dir.display()));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Existing::Keep,
        Err(error) => return Err(io("read", error)),
    };

    let top = detect_single_top_dir(archive)
        .map_err(|e| format!("the Station {id} archive layout is invalid: {e}"))?;
    let stage = Staged::new(&dir).map_err(|e| io("stage", e))?;
    tarball::unpack_tree_under(
        archive,
        Compression::Gzip,
        &top,
        stage.path(),
        Symlinks::Reject,
    )
    .map_err(|e| format!("the Station {id} archive does not unpack: {e}"))?;

    verify_required_files(stage.path(), id)?;
    smoke_test(root, stage.path(), id)?;

    stage::seal(stage.path()).map_err(|e| io("set ownership and modes", e))?;
    stage.publish(existing).map_err(|e| io("publish", e))?;
    Ok(true)
}

/// Scans `archive` to verify every entry lies under one single safe top-level directory (stripping
/// leading `./`) and rejects any path traversal (`..`), absolute paths, or multiple top-level
/// entries.
fn detect_single_top_dir(archive: &Path) -> Result<String, String> {
    let file = io::BufReader::new(fs::File::open(archive).map_err(|e| e.to_string())?);
    let gz = flate2::bufread::GzDecoder::new(file);
    let mut tar = tar::Archive::new(gz);
    let mut top_dir: Option<String> = None;

    for (count, entry) in tar.entries().map_err(|e| e.to_string())?.enumerate() {
        if count >= MAX_INSPECT_ENTRIES {
            return Err(format!("more than {MAX_INSPECT_ENTRIES} entries"));
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        let path = entry.path().map_err(|e| e.to_string())?;
        let mut normal_parts = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => normal_parts.push(part),
                Component::CurDir => {}
                _ => {
                    return Err(format!("entry {} leaves the folder", path.display()));
                }
            }
        }
        let Some(first) = normal_parts.first() else {
            // Bare "." directory entry is harmless; anything else is invalid.
            if kind == tar::EntryType::Directory {
                continue;
            }
            return Err(format!("entry {} has no name", path.display()));
        };
        let Some(first_str) = first.to_str() else {
            return Err("top-level folder name is not valid UTF-8".into());
        };
        if !stage::plain_name(first_str) {
            return Err(format!("invalid top-level folder {first_str:?}"));
        }
        if normal_parts.len() == 1 && kind != tar::EntryType::Directory {
            return Err(format!(
                "top-level entry {} is not a folder",
                path.display()
            ));
        }
        match &top_dir {
            None => top_dir = Some(first_str.to_owned()),
            Some(existing) if existing == first_str => {}
            Some(existing) => {
                return Err(format!(
                    "archive has multiple top-level folders ({existing} and {first_str})"
                ));
            }
        }
    }

    top_dir.ok_or_else(|| "archive is empty".to_owned())
}

fn verify_required_files(staged: &Path, id: &str) -> Result<(), String> {
    for &(rel, must_exec) in REQUIRED_FILES {
        let path = staged.join(rel);
        let ok = fs::symlink_metadata(&path).is_ok_and(|meta| {
            meta.is_file() && (!must_exec || meta.permissions().mode() & 0o111 != 0)
        });
        if !ok {
            let kind = if must_exec { "executable " } else { "" };
            return Err(format!("the Station {id} archive has no {kind}{rel}"));
        }
    }
    Ok(())
}

fn find_host_node(root: &Path) -> Option<PathBuf> {
    [root.join("bin/node"), root.join("node/current/bin/node")]
        .into_iter()
        .find(|candidate| {
            fs::metadata(candidate)
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn smoke_test(root: &Path, staged: &Path, id: &str) -> Result<(), String> {
    let scratch = tempfile::Builder::new()
        .prefix("orbit-station-check-")
        .tempdir()
        .map_err(|e| format!("Station {id}: scratch home: {e}"))?;
    let home = scratch.path();
    let binary = staged.join(BINARY_NAME);
    let output = super::tools::run_unpacked(|| {
        let mut command = BoundedCommand::new(&binary, SMOKE_CHECK_LIMIT);
        command
            .arg("--version")
            .env_clear()
            .env("PATH", CHECK_PATH)
            .env("HOME", home)
            .env("TMPDIR", home)
            .current_dir(home)
            .discard_stderr();
        command
    })
    .map_err(|_| format!("Station {id} conn-server --version does not run"))?;
    if !output.success() || output.stdout_lossy().trim().is_empty() {
        return Err(format!("Station {id} conn-server --version failed"));
    }

    if let Some(node) = find_host_node(root) {
        let sdk_entry = staged.join("sdk-host/index.mjs");
        let check = super::tools::run_unpacked(|| {
            let mut command = BoundedCommand::new(&node, SMOKE_CHECK_LIMIT);
            command
                .args(["--check"])
                .arg(&sdk_entry)
                .env_clear()
                .env("PATH", CHECK_PATH)
                .env("HOME", home)
                .env("TMPDIR", home)
                .current_dir(home);
            command
        })
        .map_err(|_| format!("Station {id} sdk-host syntax check failed to start"))?;
        if !check.success() {
            let tail = orbit_redact::redact_tail(&check.stderr_lossy(), 5);
            return Err(format!("Station {id} sdk-host syntax check failed: {tail}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression as GzCompression;
    use flate2::write::GzEncoder;

    fn build_tarball(
        dir: &Path,
        name: &str,
        add: impl FnOnce(&mut tar::Builder<GzEncoder<fs::File>>),
    ) -> PathBuf {
        let path = dir.join(name);
        let gz = GzEncoder::new(fs::File::create(&path).unwrap(), GzCompression::fast());
        let mut builder = tar::Builder::new(gz);
        add(&mut builder);
        builder.into_inner().unwrap().finish().unwrap();
        path
    }

    fn append_file(
        builder: &mut tar::Builder<GzEncoder<fs::File>>,
        path: &str,
        mode: u32,
        body: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        builder.append_data(&mut header, path, body).unwrap();
    }

    fn valid_station_tarball(dir: &Path, top: &str) -> PathBuf {
        build_tarball(dir, "station.tar.gz", |b| {
            append_file(
                b,
                &format!("{top}/conn-server"),
                0o755,
                b"#!/bin/sh\necho 'conn-server 0.7.7'\n",
            );
            append_file(b, &format!("{top}/chrome.json"), 0o644, b"{}");
            append_file(
                b,
                &format!("{top}/sdk-host/index.mjs"),
                0o644,
                b"export const ok = true;\n",
            );
            append_file(
                b,
                &format!("{top}/sdk-host/drivers/claude.mjs"),
                0o644,
                b"export default {};\n",
            );
            append_file(
                b,
                &format!("{top}/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"),
                0o644,
                b"{\"name\":\"@anthropic-ai/claude-agent-sdk\",\"version\":\"0.1.0\"}",
            );
        })
    }

    #[test]
    fn station_id_accepts_40_hex_sha_and_semver_only() {
        assert!(is_station_id(&"a".repeat(40)));
        assert!(is_station_id("0.7.3"));
        assert!(is_station_id("0.7.7-rc.1"));
        for bad in [
            "",
            "current",
            ".stage",
            &"A".repeat(40),
            &"a".repeat(39),
            "0.7",
            "v0.7.3",
            "../0.7.3",
        ] {
            assert!(!is_station_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn install_unpacks_validates_seals_and_is_idempotent() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let archive = valid_station_tarball(tmp.path(), "conn-server-0.7.7-linux-x64");
        let sha = "a".repeat(40);

        assert_eq!(install(&root, &sha, &archive), Ok(true));
        let dest = root.join("conn-server").join(&sha);
        assert!(is_installed(&dest));
        assert_eq!(
            fs::metadata(dest.join("conn-server"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        // Repeat is a no-op.
        assert_eq!(install(&root, &sha, &archive), Ok(false));

        // Flipping `current` resolves cleanly.
        std::os::unix::fs::symlink(&sha, root.join("conn-server/current")).unwrap();
        let (active_id, active_bin) = active_station(&root).unwrap();
        assert_eq!(active_id, sha);
        assert_eq!(
            active_bin,
            fs::canonicalize(dest.join("conn-server")).unwrap()
        );
    }

    #[test]
    fn install_rejects_symlinks_missing_files_multiple_top_dirs_and_traversal() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");

        // Symlink inside tarball is rejected.
        let symlink_tar = build_tarball(tmp.path(), "symlink.tar.gz", |b| {
            append_file(
                b,
                "conn-server-0.7.7-linux-x64/conn-server",
                0o755,
                b"#!/bin/sh\necho ok\n",
            );
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, "conn-server-0.7.7-linux-x64/evil", "/etc/passwd")
                .unwrap();
        });
        let err = install(&root, "0.7.7", &symlink_tar).unwrap_err();
        assert!(err.contains("Symlink"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        // Missing required file (`sdk-host/index.mjs`) is rejected and leaves nothing published.
        let missing_tar = build_tarball(tmp.path(), "missing.tar.gz", |b| {
            append_file(
                b,
                "conn-server-0.7.7-linux-x64/conn-server",
                0o755,
                b"#!/bin/sh\necho ok\n",
            );
            append_file(b, "conn-server-0.7.7-linux-x64/chrome.json", 0o644, b"{}");
        });
        let err = install(&root, "0.7.7", &missing_tar).unwrap_err();
        assert!(err.contains("sdk-host/index.mjs"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        // Multiple top-level dirs rejected.
        let multi_tar = build_tarball(tmp.path(), "multi.tar.gz", |b| {
            append_file(b, "dir-a/conn-server", 0o755, b"#!/bin/sh\necho ok\n");
            append_file(b, "dir-b/chrome.json", 0o644, b"{}");
        });
        let err = install(&root, "0.7.7", &multi_tar).unwrap_err();
        assert!(err.contains("multiple top-level folders"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        // Path traversal rejected.
        let traversal_tar = build_tarball(tmp.path(), "traversal.tar.gz", |b| {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..15].copy_from_slice(b"../escaped-file");
            header.set_size(1);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            b.append(&header, &b"x"[..]).unwrap();
        });
        let err = install(&root, "0.7.7", &traversal_tar).unwrap_err();
        assert!(err.contains("leaves the folder"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());
    }

    #[test]
    fn install_runs_node_syntax_check_when_host_node_exists() {
        let _guard = super::super::stub_runs();
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("opt/orbit-runtime");
        let node = root.join("bin/node");
        fs::create_dir_all(node.parent().unwrap()).unwrap();
        // Stub node that fails when `--check` is passed a file containing "SYNTAX_ERR".
        fs::write(
            &node,
            "#!/bin/sh\nif [ \"$1\" = --check ] && grep -q SYNTAX_ERR \"$2\"; then echo 'bad syntax' >&2; exit 1; fi\nexit 0\n",
        )
        .unwrap();
        fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();

        let bad_js = build_tarball(tmp.path(), "bad-js.tar.gz", |b| {
            let top = "conn-server-0.7.7-linux-x64";
            append_file(
                b,
                &format!("{top}/conn-server"),
                0o755,
                b"#!/bin/sh\necho ok\n",
            );
            append_file(b, &format!("{top}/chrome.json"), 0o644, b"{}");
            append_file(
                b,
                &format!("{top}/sdk-host/index.mjs"),
                0o644,
                b"SYNTAX_ERR\n",
            );
            append_file(b, &format!("{top}/sdk-host/drivers/claude.mjs"), 0o644, b"");
            append_file(
                b,
                &format!("{top}/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"),
                0o644,
                b"{}",
            );
        });
        let err = install(&root, "0.7.7", &bad_js).unwrap_err();
        assert!(err.contains("sdk-host syntax check failed"), "{err}");
        assert!(!root.join("conn-server/0.7.7").exists());

        let good = valid_station_tarball(tmp.path(), "conn-server-0.7.7-linux-x64");
        assert_eq!(install(&root, "0.7.7", &good), Ok(true));
    }
}
