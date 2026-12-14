//! A file write that readers never see half done.

use std::{
    ffi::OsStr,
    fs, io,
    io::Write,
    path::{Path, PathBuf},
};

const MAX_TEMP_ATTEMPTS: usize = 32;

/// Writes `bytes` through a unique temp file next to `path`, then renames it into place, so
/// readers never see half a file. Creates the parent folder. On Unix the file gets `mode`.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let file_name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "atomic write path has no file name",
        )
    })?;
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }
    write_atomic_with_candidates(path, bytes, mode, || temp_path_for(path, file_name))
}

/// Writes `bytes` to a new `tmp` file with `mode`, syncs, and renames it to `path`.
///
/// Fails with [`io::ErrorKind::AlreadyExists`] if `tmp` is already occupied, leaving that entry
/// untouched. Removes `tmp` on error only when this call created it.
pub fn write_atomic_to(tmp: &Path, path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let file = create_temp_file(tmp, mode)?;
    finish_atomic_write(file, tmp, path, bytes, mode)
}

pub(crate) fn write_atomic_with_candidates(
    path: &Path,
    bytes: &[u8],
    mode: u32,
    mut next_tmp: impl FnMut() -> PathBuf,
) -> io::Result<()> {
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let tmp = next_tmp();
        match create_temp_file(&tmp, mode) {
            Ok(file) => return finish_atomic_write(file, &tmp, path, bytes, mode),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not create a unique temp file for {} after {MAX_TEMP_ATTEMPTS} attempts",
            path.display()
        ),
    ))
}

fn temp_path_for(path: &Path, file_name: &OsStr) -> PathBuf {
    let mut tmp_name = file_name.to_os_string();
    tmp_name.push(format!(".tmp-{}", crate::uuid_v4()));
    path.with_file_name(tmp_name)
}

fn create_temp_file(tmp: &Path, mode: u32) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, mode);
    #[cfg(not(unix))]
    let _ = mode;
    options.open(tmp)
}

fn finish_atomic_write(
    mut file: fs::File,
    tmp: &Path,
    path: &Path,
    bytes: &[u8],
    mode: u32,
) -> io::Result<()> {
    let write_result = (|| -> io::Result<()> {
        // `mode` applies only to a new file, under the umask; set it on the open file as well.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(tmp, path)
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    write_result
}

/// [`write_atomic`] with a file only the owner can read (0600).
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic(path, bytes, 0o600)
}

/// If `name` is a temporary file created by [`write_atomic`] — either the current
/// `<name>.tmp-<uuid>` format or the legacy `<stem>.tmp-<pid>` format — returns the base name
/// before `.tmp-`.
pub fn strip_atomic_temp_suffix(name: &str) -> Option<&str> {
    let (prefix, suffix) = name.rsplit_once(".tmp-")?;
    let is_legacy_pid = !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit());
    let is_uuid = is_lowercase_uuid(suffix);
    (is_legacy_pid || is_uuid).then_some(prefix)
}

fn is_lowercase_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
    })
}

/// The file a chain of symlinks at `path` ends in (`resolveSymlinkTarget`,
/// `packages/shared/src/symlink.ts`), so an atomic rename replaces the target and keeps the
/// link. A relative link resolves from the folder the link really lives in. The target may not
/// exist yet. Fails on a cycle or a chain longer than 40 links.
pub fn resolve_symlink_target(path: &Path) -> io::Result<PathBuf> {
    const MAX_HOPS: usize = 40;
    let mut current = std::path::absolute(path)?;
    for _ in 0..=MAX_HOPS {
        let link = match fs::read_link(&current) {
            Ok(link) => link,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.kind() == io::ErrorKind::InvalidInput =>
            {
                return Ok(current);
            }
            Err(error) => return Err(error),
        };
        let Some(dir) = current.parent() else {
            return Ok(current);
        };
        let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned());
        current = dir.join(link);
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_TEMP_ATTEMPTS, resolve_symlink_target, strip_atomic_temp_suffix, temp_path_for,
        write_atomic, write_atomic_to, write_atomic_with_candidates, write_private,
    };
    use std::{
        ffi::OsString,
        fs, io,
        path::{Path, PathBuf},
        sync::{Arc, Barrier},
        thread,
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("conn-support-fs-{tag}-{}", crate::uuid_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn dir_entries(dir: &Path) -> Vec<OsString> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|e| e.ok().map(|e| e.file_name()))
            .collect();
        names.sort();
        names
    }

    #[cfg(unix)]
    #[test]
    fn resolves_relative_absolute_and_dangling_links() {
        let dir = TempDir::new("link");
        let real = fs::canonicalize({
            fs::create_dir_all(dir.0.join("dotfiles")).expect("folders");
            &dir.0
        })
        .expect("real dir");
        let target = real.join("dotfiles/file.json");
        std::os::unix::fs::symlink("dotfiles/file.json", dir.0.join("relative")).expect("link");
        std::os::unix::fs::symlink(dir.0.join("relative"), dir.0.join("chain")).expect("link");
        assert_eq!(
            resolve_symlink_target(&dir.0.join("relative")).expect("relative"),
            target,
            "relative link resolves from link parent"
        );
        assert_eq!(
            resolve_symlink_target(&dir.0.join("chain")).expect("chain"),
            target,
            "chained link resolves to final target"
        );
        assert_eq!(
            resolve_symlink_target(&dir.0.join("plain.json")).expect("no link"),
            dir.0.join("plain.json"),
            "non-link path resolves to itself"
        );
        std::os::unix::fs::symlink("loop", dir.0.join("loop")).expect("link");
        assert!(
            resolve_symlink_target(&dir.0.join("loop")).is_err(),
            "symlink cycle must fail"
        );
    }

    #[test]
    fn replaces_the_file_and_leaves_no_temp() {
        let dir = TempDir::new("replace");
        let path = dir.0.join("nested").join("state.json");
        write_atomic(&path, b"one", 0o644).expect("first write");
        write_atomic(&path, b"two", 0o644).expect("second write");
        assert_eq!(fs::read(&path).expect("read"), b"two", "latest write wins");
        let names = dir_entries(path.parent().expect("parent"));
        assert_eq!(
            names,
            vec![OsString::from("state.json")],
            "only the file itself: {names:?}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o777, 0o644, "explicit 0644 mode preserved");
            write_private(&path, b"secret").expect("private write");
            let mode = fs::metadata(&path).expect("metadata").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "owner only");
        }
    }

    #[test]
    fn overlapping_saves_to_one_target_keep_whole_payloads_and_no_leftovers() {
        let dir = TempDir::new("overlap-one");
        let path = dir.0.join("state.json");
        let payload_a = vec![b'A'; 64 * 1024];
        let payload_b = vec![b'B'; 96 * 1024];

        for round in 0..48 {
            let barrier = Arc::new(Barrier::new(2));
            let path_a = path.clone();
            let path_b = path.clone();
            let data_a = payload_a.clone();
            let data_b = payload_b.clone();
            let b_a = Arc::clone(&barrier);
            let b_b = Arc::clone(&barrier);

            let t1 = thread::spawn(move || {
                b_a.wait();
                write_atomic(&path_a, &data_a, 0o600)
            });
            let t2 = thread::spawn(move || {
                b_b.wait();
                write_atomic(&path_b, &data_b, 0o600)
            });

            t1.join()
                .expect("writer A panicked")
                .unwrap_or_else(|e| panic!("round {round}: writer A failed: {e}"));
            t2.join()
                .expect("writer B panicked")
                .unwrap_or_else(|e| panic!("round {round}: writer B failed: {e}"));

            let actual = fs::read(&path).expect("read destination");
            assert!(
                actual == payload_a || actual == payload_b,
                "round {round}: destination payload was mixed or truncated (len={})",
                actual.len()
            );
            assert_eq!(
                dir_entries(&dir.0),
                vec![OsString::from("state.json")],
                "round {round}: leftover temp files found"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "round {round}: mode must remain 0600");
            }
        }
    }

    #[test]
    fn overlapping_saves_to_same_stem_targets_never_mix_payloads() {
        let dir = TempDir::new("overlap-stem");
        let json_path = dir.0.join("state.json");
        let toml_path = dir.0.join("state.toml");
        let json_payload = vec![b'{'; 64 * 1024];
        let toml_payload = vec![b'#'; 96 * 1024];

        for round in 0..48 {
            let barrier = Arc::new(Barrier::new(2));
            let jp = json_path.clone();
            let tp = toml_path.clone();
            let jd = json_payload.clone();
            let td = toml_payload.clone();
            let bj = Arc::clone(&barrier);
            let bt = Arc::clone(&barrier);

            let t1 = thread::spawn(move || {
                bj.wait();
                write_atomic(&jp, &jd, 0o644)
            });
            let t2 = thread::spawn(move || {
                bt.wait();
                write_atomic(&tp, &td, 0o644)
            });

            t1.join()
                .expect("json writer panicked")
                .unwrap_or_else(|e| panic!("round {round}: json writer failed: {e}"));
            t2.join()
                .expect("toml writer panicked")
                .unwrap_or_else(|e| panic!("round {round}: toml writer failed: {e}"));

            assert_eq!(
                fs::read(&json_path).expect("read json"),
                json_payload,
                "round {round}: state.json received wrong or mixed payload"
            );
            assert_eq!(
                fs::read(&toml_path).expect("read toml"),
                toml_payload,
                "round {round}: state.toml received wrong or mixed payload"
            );
            assert_eq!(
                dir_entries(&dir.0),
                vec![OsString::from("state.json"), OsString::from("state.toml")],
                "round {round}: leftover temp files found"
            );
        }
    }

    #[test]
    fn write_atomic_to_refuses_occupied_file_or_symlink_without_touching_it() {
        let dir = TempDir::new("occupied-direct");
        let dest = dir.0.join("dest.json");
        fs::write(&dest, b"prior").expect("write prior dest");

        let occupied_file = dir.0.join("occupied.tmp");
        fs::write(&occupied_file, b"keep-file").expect("write occupied file");
        let err = write_atomic_to(&occupied_file, &dest, b"new", 0o600)
            .expect_err("occupied file must be refused");
        assert_eq!(
            err.kind(),
            io::ErrorKind::AlreadyExists,
            "occupied file must fail with AlreadyExists"
        );
        assert_eq!(
            fs::read(&occupied_file).expect("read occupied file"),
            b"keep-file",
            "occupied file must survive unchanged"
        );
        assert_eq!(
            fs::read(&dest).expect("read dest"),
            b"prior",
            "prior destination must survive unchanged"
        );

        #[cfg(unix)]
        {
            let target = dir.0.join("victim.txt");
            fs::write(&target, b"keep-target").expect("write victim");
            let occupied_link = dir.0.join("occupied-link.tmp");
            std::os::unix::fs::symlink(&target, &occupied_link).expect("create symlink");
            let err = write_atomic_to(&occupied_link, &dest, b"new", 0o600)
                .expect_err("occupied symlink must be refused");
            assert_eq!(
                err.kind(),
                io::ErrorKind::AlreadyExists,
                "occupied symlink must fail with AlreadyExists"
            );
            assert!(
                fs::symlink_metadata(&occupied_link)
                    .expect("symlink metadata")
                    .file_type()
                    .is_symlink(),
                "occupied symlink must remain a symlink"
            );
            assert_eq!(
                fs::read(&target).expect("read victim"),
                b"keep-target",
                "symlink target must survive unchanged"
            );
            assert_eq!(
                fs::read(&dest).expect("read dest"),
                b"prior",
                "prior destination must survive unchanged"
            );

            let missing_target = dir.0.join("does-not-exist.txt");
            let dangling_link = dir.0.join("dangling-link.tmp");
            std::os::unix::fs::symlink(&missing_target, &dangling_link)
                .expect("create dangling symlink");
            let err = write_atomic_to(&dangling_link, &dest, b"new", 0o600)
                .expect_err("dangling symlink must be refused");
            assert_eq!(
                err.kind(),
                io::ErrorKind::AlreadyExists,
                "dangling symlink must fail with AlreadyExists"
            );
            assert!(
                fs::symlink_metadata(&dangling_link)
                    .expect("dangling metadata")
                    .file_type()
                    .is_symlink(),
                "dangling symlink must remain a symlink"
            );
            assert!(
                !missing_target.exists(),
                "dangling symlink target must not be created"
            );
        }
    }

    #[test]
    fn write_atomic_does_not_clobber_legacy_pid_tmp_file_or_symlink() {
        let dir = TempDir::new("legacy-pid-occupied");
        let dest = dir.0.join("state.json");
        let legacy_tmp = dir.0.join(format!("state.tmp-{}", std::process::id()));
        #[cfg(unix)]
        {
            let victim = dir.0.join("victim.txt");
            fs::write(&victim, b"untouched").expect("write victim");
            std::os::unix::fs::symlink(&victim, &legacy_tmp).expect("create legacy symlink");
            write_atomic(&dest, b"fresh", 0o600).expect("write_atomic must use unique temp name");
            assert_eq!(
                fs::read(&dest).expect("read dest"),
                b"fresh",
                "dest updated"
            );
            assert!(
                fs::symlink_metadata(&legacy_tmp)
                    .expect("legacy link metadata")
                    .file_type()
                    .is_symlink(),
                "preexisting legacy-named symlink must survive"
            );
            assert_eq!(
                fs::read(&victim).expect("read victim"),
                b"untouched",
                "symlink target must survive unchanged"
            );
        }
        #[cfg(not(unix))]
        {
            fs::write(&legacy_tmp, b"untouched").expect("write legacy file");
            write_atomic(&dest, b"fresh", 0o600).expect("write_atomic must use unique temp name");
            assert_eq!(
                fs::read(&dest).expect("read dest"),
                b"fresh",
                "dest updated"
            );
            assert_eq!(
                fs::read(&legacy_tmp).expect("read legacy"),
                b"untouched",
                "preexisting legacy-named file must survive"
            );
        }
    }

    #[test]
    fn retries_past_occupied_file_and_symlinks_without_modifying_them() {
        let dir = TempDir::new("retry-occupied");
        let dest = dir.0.join("state.json");
        fs::write(&dest, b"prior").expect("write prior dest");

        let occupied_file = dir.0.join("cand-1.tmp");
        fs::write(&occupied_file, b"keep-file").expect("write occupied file");

        let mut candidates = vec![occupied_file.clone()];
        #[cfg(unix)]
        let (victim, occupied_link, dangling_link, missing_target) = {
            let victim = dir.0.join("victim.txt");
            fs::write(&victim, b"keep-victim").expect("write victim");
            let occupied_link = dir.0.join("cand-2.tmp");
            std::os::unix::fs::symlink(&victim, &occupied_link).expect("create symlink");
            let missing_target = dir.0.join("never-created.txt");
            let dangling_link = dir.0.join("cand-3.tmp");
            std::os::unix::fs::symlink(&missing_target, &dangling_link)
                .expect("create dangling symlink");
            candidates.push(occupied_link.clone());
            candidates.push(dangling_link.clone());
            (victim, occupied_link, dangling_link, missing_target)
        };
        let fresh = dir.0.join("cand-fresh.tmp");
        candidates.push(fresh.clone());

        let mut iter = candidates.into_iter();
        write_atomic_with_candidates(&dest, b"updated", 0o600, || {
            iter.next().expect("enough candidates")
        })
        .expect("should succeed on first free candidate");

        assert_eq!(
            fs::read(&dest).expect("read dest"),
            b"updated",
            "destination replaced with new payload"
        );
        assert!(
            !fresh.exists(),
            "used temp file must be renamed away with no leftover"
        );
        assert_eq!(
            fs::read(&occupied_file).expect("read occupied file"),
            b"keep-file",
            "occupied file must survive unchanged"
        );
        #[cfg(unix)]
        {
            assert!(
                fs::symlink_metadata(&occupied_link)
                    .expect("occupied link metadata")
                    .file_type()
                    .is_symlink(),
                "occupied symlink must survive"
            );
            assert_eq!(
                fs::read(&victim).expect("read victim"),
                b"keep-victim",
                "occupied symlink target must survive unchanged"
            );
            assert!(
                fs::symlink_metadata(&dangling_link)
                    .expect("dangling link metadata")
                    .file_type()
                    .is_symlink(),
                "dangling symlink must survive"
            );
            assert!(
                !missing_target.exists(),
                "dangling symlink target must remain absent"
            );
        }
    }

    #[test]
    fn stops_after_bounded_retries_when_all_candidates_are_occupied() {
        let dir = TempDir::new("bounded-retries");
        let dest = dir.0.join("state.json");
        fs::write(&dest, b"prior").expect("write prior dest");
        let occupied = dir.0.join("always-taken.tmp");
        fs::write(&occupied, b"occupant").expect("write occupant");

        let mut attempts = 0usize;
        let err = write_atomic_with_candidates(&dest, b"new", 0o600, || {
            attempts += 1;
            occupied.clone()
        })
        .expect_err("exhausted candidates must fail");

        assert_eq!(
            err.kind(),
            io::ErrorKind::AlreadyExists,
            "exhausted candidates must report AlreadyExists"
        );
        assert_eq!(
            attempts, MAX_TEMP_ATTEMPTS,
            "retries must stop at MAX_TEMP_ATTEMPTS"
        );
        assert_eq!(
            fs::read(&occupied).expect("read occupant"),
            b"occupant",
            "occupied candidate must survive unchanged"
        );
        assert_eq!(
            fs::read(&dest).expect("read dest"),
            b"prior",
            "prior destination must survive unchanged"
        );
    }

    #[test]
    fn failure_before_rename_cleans_only_own_temp_and_preserves_prior_state() {
        let dir = TempDir::new("fail-before-rename");
        // Destination is a non-empty directory so creating, writing, and syncing the unique temp
        // file succeed, and `fs::rename(tmp, dest)` fails independent of any temp name.
        let dest_dir = dir.0.join("state.json");
        fs::create_dir(&dest_dir).expect("create blocking directory");
        fs::write(dest_dir.join("marker"), b"keep").expect("populate blocking directory");
        let sibling = dir.0.join("keep-sibling.txt");
        fs::write(&sibling, b"untouched").expect("write sibling");

        let err = write_atomic(&dest_dir, b"new-data", 0o600)
            .expect_err("rename over directory must fail");
        assert!(
            err.kind() != io::ErrorKind::AlreadyExists,
            "rename failure must not be masked as retry exhaustion: {err}"
        );
        assert_eq!(
            dir_entries(&dir.0),
            vec![
                OsString::from("keep-sibling.txt"),
                OsString::from("state.json"),
            ],
            "failed write must clean up its own unique temp file and leave siblings untouched"
        );
        assert_eq!(
            fs::read(&sibling).expect("read sibling"),
            b"untouched",
            "unrelated sibling must remain intact"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_dir = TempDir::new("readonly-parent");
            let dest = ro_dir.0.join("state.json");
            write_private(&dest, b"prior-payload").expect("seed destination");
            fs::set_permissions(&ro_dir.0, fs::Permissions::from_mode(0o500))
                .expect("make parent read-only");
            let err = write_private(&dest, b"new-payload")
                .expect_err("write into read-only parent must fail before rename");
            fs::set_permissions(&ro_dir.0, fs::Permissions::from_mode(0o700))
                .expect("restore parent permissions");
            assert_eq!(
                err.kind(),
                io::ErrorKind::PermissionDenied,
                "read-only parent must fail with PermissionDenied"
            );
            assert_eq!(
                fs::read(&dest).expect("read prior destination"),
                b"prior-payload",
                "prior destination must remain intact after pre-rename failure"
            );
            assert_eq!(
                dir_entries(&ro_dir.0),
                vec![OsString::from("state.json")],
                "no temp file left behind after pre-rename failure"
            );
        }
    }

    #[test]
    fn strip_atomic_temp_suffix_recognizes_legacy_and_current_temp_names() {
        let ref_id = "0123456789abcdef0123456789abcdef";
        let current_path = temp_path_for(Path::new(ref_id), std::ffi::OsStr::new(ref_id));
        let current_name = current_path
            .file_name()
            .and_then(|n| n.to_str())
            .expect("utf-8 temp name");
        assert_eq!(
            strip_atomic_temp_suffix(current_name),
            Some(ref_id),
            "current write_atomic temp name must be recognized: {current_name}"
        );
        assert_eq!(
            strip_atomic_temp_suffix(&format!("{ref_id}.tmp-4242")),
            Some(ref_id),
            "legacy pid temp name must be recognized"
        );
        assert_eq!(
            strip_atomic_temp_suffix("state.json.tmp-550e8400-e29b-41d4-a716-446655440000"),
            Some("state.json"),
            "full file name including extension must be preserved"
        );
        for invalid in [
            ref_id,
            "not-a-secret-file.txt",
            "0123456789abcdef0123456789abcdef.tmp-",
            "0123456789abcdef0123456789abcdef.tmp-not-valid",
            "0123456789abcdef0123456789abcdef.tmp-550E8400-E29B-41D4-A716-446655440000",
        ] {
            assert_eq!(
                strip_atomic_temp_suffix(invalid),
                None,
                "unrelated or malformed name must not match: {invalid}"
            );
        }
    }
}
