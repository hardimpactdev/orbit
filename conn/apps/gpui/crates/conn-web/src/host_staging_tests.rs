use super::*;
use crate::official::tests::{MockVerifier, host_plist, release_pins, write_nested_commander};
use crate::spawn::{InheritFd, spawn_detached};
use std::ffi::OsString;
use std::io::{BufRead as _, BufReader};

// A concurrent spawn can temporarily own even a close-on-exec descriptor until exec.
// Exclude just the spawn syscall while dropping a lock whose release we check immediately.
fn drop_lock<T>(lock: T) {
    let _guard = crate::spawn::TEST_SPAWNS.write().expect("spawn barrier");
    drop(lock);
}

fn mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

/// A development `Commander CEF Host.app` as `Commander Dev.app` ships it, plus the signature
/// directory a signed build adds and a symlink that stays inside.
fn dev_source(root: &Path) -> PathBuf {
    let bundle = root
        .join("Commander Dev.app/Contents/Helpers")
        .join(OFFICIAL_CEF_HOST_APP_NAME);
    let macos = bundle.join("Contents/MacOS");
    fs::create_dir_all(&macos).expect("dirs");
    fs::create_dir_all(bundle.join("Contents/_CodeSignature")).expect("dirs");
    fs::write(bundle.join("Contents/Info.plist"), b"<plist>dev</plist>").expect("plist");
    fs::write(
        bundle.join("Contents/_CodeSignature/CodeResources"),
        b"seal",
    )
    .expect("seal");
    std::os::unix::fs::symlink("../Info.plist", bundle.join("Contents/MacOS/Info-link"))
        .expect("symlink");
    let host = macos.join(OFFICIAL_HOST_BIN_NAME);
    fs::write(&host, b"#!/bin/sh\nexit 0\n").expect("host");
    mode(&host, 0o755);
    bundle
}

fn stage_dir(root: &Path) -> PathBuf {
    root.join("cef").join(official::STAGED_HOST_DIR_DEV)
}

fn host_ino(bundle: &Path) -> u64 {
    fs::metadata(bundle.join("Contents/MacOS").join(OFFICIAL_HOST_BIN_NAME))
        .expect("host")
        .ino()
}

fn stage_entries(stage: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(stage)
        .expect("read")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with(STAGE_PREFIX))
        .collect();
    names.sort();
    names
}

fn assert_single_links(bundle: &Path) {
    for (path, entry) in manifest(bundle, true).expect("staged files are single-link") {
        if let Entry::File { .. } = entry {
            let meta = fs::symlink_metadata(bundle.join(&path)).expect("meta");
            assert_eq!(meta.nlink(), 1, "{}", path.display());
        }
    }
}

fn stage_dev(source: &Path, stage: &Path) -> Result<StagedHost, WebError> {
    stage_host_bundle(source, stage, &StageCheck::Dev, None)
}

#[test]
fn a_development_bundle_is_cloned_reused_and_swapped() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());

    let staged = stage_dev(&source, &stage).expect("first stage");
    let final_bundle = stage.join(OFFICIAL_CEF_HOST_APP_NAME);
    assert_eq!(staged.bundle, final_bundle, "final bundle path");
    assert_eq!(
        staged.exe,
        final_bundle.join("Contents/MacOS/conn-cef-host"),
        "final executable"
    );
    assert_eq!(
        fs::metadata(&stage).expect("stage").mode() & 0o777,
        0o700,
        "a new staging directory is private"
    );
    assert_single_links(&final_bundle);
    verify_dev_copy(&source, &final_bundle).expect("exact copy");
    assert!(stage_entries(&stage).is_empty(), "no copy left under way");
    let first = host_ino(&final_bundle);
    drop_lock(staged);

    // Unchanged: reused as it is, shared lock and all.
    let staged = stage_dev(&source, &stage).expect("reuse");
    assert_eq!(host_ino(&final_bundle), first, "reused without a new copy");
    assert!(!staging_lock_is_free(&stage).expect("probe"), "held shared");
    drop_lock(staged);
    assert!(staging_lock_is_free(&stage).expect("probe"), "released");

    // A changed source replaces the staged copy, pruning stale copies first.
    let stale = stage.join(".stage-1-dead");
    fs::create_dir_all(stale.join("x/y")).expect("stale");
    fs::write(stale.join("x/y/z"), b"z").expect("stale file");
    fs::write(
        source.join("Contents/MacOS/conn-cef-host"),
        b"#!/bin/sh\nexit 1\n",
    )
    .expect("edit");
    let staged = stage_dev(&source, &stage).expect("replace");
    assert_ne!(host_ino(&final_bundle), first, "a new copy");
    assert_eq!(
        fs::read(&staged.exe).expect("read"),
        b"#!/bin/sh\nexit 1\n",
        "with the new contents"
    );
    assert!(
        stage_entries(&stage).is_empty(),
        "stale and swapped-out copies are gone"
    );
    assert_single_links(&final_bundle);
    drop_lock(staged);

    // A tampered staged copy is replaced too.
    fs::write(final_bundle.join("Contents/Info.plist"), b"tampered").expect("tamper");
    drop(stage_dev(&source, &stage).expect("repair"));
    verify_dev_copy(&source, &final_bundle).expect("repaired");
}

#[test]
fn a_swap_replaces_an_existing_copy_atomically() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    drop(stage_dev(&source, &stage).expect("stage"));
    let final_bundle = stage.join(OFFICIAL_CEF_HOST_APP_NAME);
    let old = fs::metadata(&final_bundle).expect("old").ino();
    let candidate_dir = stage.join(".stage-swap");
    fs::create_dir(&candidate_dir).expect("dir");
    let candidate = candidate_dir.join(OFFICIAL_CEF_HOST_APP_NAME);
    clonefile_nofollow(&source, &candidate).expect("clone");
    let new = fs::metadata(&candidate).expect("new").ino();
    swap_into_place(&candidate, &final_bundle).expect("swap");
    assert_eq!(
        fs::metadata(&final_bundle).expect("final").ino(),
        new,
        "new copy in place"
    );
    assert_eq!(
        fs::metadata(&candidate).expect("swapped").ino(),
        old,
        "old copy swapped out"
    );
}

#[test]
fn a_held_lock_blocks_replacement_without_touching_anything() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    let held = stage_dev(&source, &stage).expect("stage");
    let final_bundle = stage.join(OFFICIAL_CEF_HOST_APP_NAME);
    let before = host_ino(&final_bundle);
    let stale = stage.join(".stage-2-stale");
    fs::create_dir(&stale).expect("stale");
    fs::write(source.join("Contents/Info.plist"), b"<plist>v2</plist>").expect("edit");

    // A second launch reuses nothing (the source changed) and may not replace.
    let err = stage_dev(&source, &stage).expect_err("blocked");
    assert!(matches!(err, WebError::Runtime(_)), "{err}");
    assert_eq!(
        host_ino(&final_bundle),
        before,
        "the staged copy is untouched"
    );
    assert!(stale.is_dir(), "nothing is pruned");
    assert!(!staging_lock_is_free(&stage).expect("probe"), "still held");

    drop_lock(held);
    drop(stage_dev(&source, &stage).expect("free now"));
    assert_ne!(host_ino(&final_bundle), before, "replaced");
    assert!(!stale.exists(), "pruned");
}

/// The parent drops its lock right after `posix_spawn`, before the child is ready: the child's
/// inherited descriptor keeps `LOCK_SH`, so a replacement fails without touching anything until
/// the child exits.
#[test]
fn an_inherited_lock_outlives_the_parent_descriptor() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    let staged = stage_dev(&source, &stage).expect("stage");
    let final_bundle = stage.join(OFFICIAL_CEF_HOST_APP_NAME);
    let before = host_ino(&final_bundle);
    let args: Vec<OsString> = vec![
        "-c".into(),
        "read _ <&3 2>/dev/null; exec sleep 30".into(),
        "sh".into(),
    ];
    let mut spawned = spawn_detached(
        Path::new("/bin/sh"),
        &args,
        Some(InheritFd {
            fd: staged.lock.as_fd(),
            flag: "--staging-lock-fd",
        }),
    )
    .expect("spawn");
    drop(staged);
    assert!(
        !staging_lock_is_free(&stage).expect("probe"),
        "the child holds it"
    );

    let stale = stage.join(".stage-3-stale");
    fs::create_dir(&stale).expect("stale");
    fs::write(source.join("Contents/Info.plist"), b"<plist>v3</plist>").expect("edit");
    assert!(
        stage_dev(&source, &stage).is_err(),
        "no replacement while the child runs"
    );
    assert_eq!(host_ino(&final_bundle), before, "untouched");
    assert!(stale.is_dir(), "not pruned");

    spawned.child.kill().expect("kill");
    spawned.child.wait().expect("reap");
    drop(stage_dev(&source, &stage).expect("replaced after the child exits"));
    assert_ne!(host_ino(&final_bundle), before, "replaced");
}

fn exdev(src: &Path, dst: &Path) -> io::Result<()> {
    // A partial result must not survive into the copy.
    fs::create_dir(dst)?;
    fs::write(dst.join("partial"), b"x")?;
    let _ = src;
    Err(io::Error::from_raw_os_error(libc::EXDEV))
}

fn eperm(_src: &Path, _dst: &Path) -> io::Result<()> {
    Err(io::Error::from_raw_os_error(libc::EPERM))
}

#[test]
fn a_cross_volume_clone_copies_into_single_link_files() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    // A hardlinked source file still becomes a single-link copy.
    fs::hard_link(
        source.join("Contents/Info.plist"),
        tmp.path().join("plist-link"),
    )
    .expect("link");
    let stage = stage_dir(tmp.path());
    let staged =
        stage_host_bundle_with(&source, &stage, &StageCheck::Dev, None, exdev).expect("copied");
    assert_single_links(&staged.bundle);
    verify_dev_copy(&source, &staged.bundle).expect("exact copy");
    assert!(!staged.bundle.join("partial").exists(), "no partial clone");
    drop_lock(staged);

    // Only EXDEV falls back to copying.
    fs::write(source.join("Contents/Info.plist"), b"<plist>v4</plist>").expect("edit");
    assert!(
        stage_host_bundle_with(&source, &stage, &StageCheck::Dev, None, eperm).is_err(),
        "other errors fail"
    );
    assert!(stage_entries(&stage).is_empty(), "and leave no copy behind");
}

#[test]
fn escaping_symlinks_and_official_helpers_are_refused() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    let escape = source.join("Contents/MacOS/escape");
    std::os::unix::fs::symlink("../../../../outside", &escape).expect("symlink");
    assert!(
        stage_dev(&source, &stage).is_err(),
        "clone: an escaping symlink"
    );
    assert!(
        stage_host_bundle_with(&source, &stage, &StageCheck::Dev, None, exdev).is_err(),
        "copy: an escaping symlink"
    );
    assert!(stage_entries(&stage).is_empty(), "nothing left behind");
    fs::remove_file(&escape).expect("rm");
    std::os::unix::fs::symlink("/etc/hosts", &escape).expect("symlink");
    assert!(stage_dev(&source, &stage).is_err(), "an absolute symlink");
    fs::remove_file(&escape).expect("rm");

    let helper = source.join("Contents/MacOS").join(OFFICIAL_HELPER_BIN_NAME);
    fs::write(&helper, b"helper").expect("helper");
    assert!(
        stage_dev(&source, &stage).is_err(),
        "official helpers in a dev host"
    );
    fs::remove_file(&helper).expect("rm");
    drop(stage_dev(&source, &stage).expect("clean source stages"));

    assert!(symlink_stays_inside(Path::new("a/b/l"), Path::new("../c")));
    assert!(symlink_stays_inside(
        Path::new("a/l"),
        Path::new("./c/../d")
    ));
    assert!(!symlink_stays_inside(Path::new("l"), Path::new("../c")));
    assert!(!symlink_stays_inside(
        Path::new("a/l"),
        Path::new("../../c")
    ));
}

#[test]
fn staging_directories_must_be_private_with_safe_ancestors() {
    for name in [
        official::STAGED_HOST_DIR_DEV,
        official::STAGED_HOST_DIR_RELEASE,
    ] {
        let tmp = tempfile::tempdir().expect("tempdir");
        let source = dev_source(tmp.path());
        // An existing 0o755 install root is fine.
        let cef = tmp.path().join("conn-gpui/cef");
        fs::create_dir_all(&cef).expect("cef");
        mode(&tmp.path().join("conn-gpui"), 0o755);
        mode(&cef, 0o755);
        let stage = cef.join(name);
        drop(stage_dev(&source, &stage).expect("0o755 ancestors"));

        mode(&stage, 0o755);
        assert!(
            stage_dev(&source, &stage).is_err(),
            "{name}: a 0o755 staging dir"
        );
        assert_eq!(
            fs::metadata(&stage).expect("stage").mode() & 0o777,
            0o755,
            "{name}: refused, not repaired"
        );
        mode(&stage, 0o700);
        mode(&cef, 0o775);
        assert!(
            stage_dev(&source, &stage).is_err(),
            "{name}: a group-writable ancestor"
        );
        mode(&cef, 0o757);
        assert!(
            stage_dev(&source, &stage).is_err(),
            "{name}: an other-writable ancestor"
        );
        mode(&cef, 0o755);
        let link = tmp.path().join("cef-link");
        std::os::unix::fs::symlink(&cef, &link).expect("symlink");
        assert!(
            stage_dev(&source, &link.join(name)).is_err(),
            "{name}: a symlinked ancestor"
        );
        let stage_link = cef.join("stage-link");
        std::os::unix::fs::symlink(&stage, &stage_link).expect("symlink");
        assert!(
            stage_dev(&source, &stage_link).is_err(),
            "{name}: a symlinked staging dir"
        );
        drop(stage_dev(&source, &stage).expect("still fine"));

        // A symlinked or foreign lock file is refused.
        let lock = stage.join(STAGING_LOCK_FILE);
        fs::remove_file(&lock).expect("rm");
        std::os::unix::fs::symlink(tmp.path().join("elsewhere"), &lock).expect("symlink");
        assert!(
            stage_dev(&source, &stage).is_err(),
            "{name}: a symlinked lock"
        );
        fs::remove_file(&lock).expect("rm");
    }
}

#[test]
fn a_release_bundle_stages_only_a_verified_pinned_copy() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let commander = write_nested_commander(tmp.path(), &host_plist()).expect("commander");
    let verifier = MockVerifier::accepting();
    let pins = release_pins(&commander, &verifier).expect("pins");
    let source = tmp
        .path()
        .join("Commander.app/Contents/Helpers")
        .join(OFFICIAL_CEF_HOST_APP_NAME);
    let stage = tmp
        .path()
        .join("cef")
        .join(official::STAGED_HOST_DIR_RELEASE);
    let check = StageCheck::Release {
        pins: &pins,
        bounds: ZipBounds::PRODUCTION,
        verifier: &verifier,
    };
    let staged = stage_host_bundle(&source, &stage, &check, None).expect("stage");
    official::verify_staged_official_cef_host(&stage, &pins, ZipBounds::PRODUCTION, &verifier)
        .expect("final path verifies");
    assert_single_links(&staged.bundle);
    let first = host_ino(&staged.bundle);
    drop_lock(staged);
    let staged = stage_host_bundle(&source, &stage, &check, None).expect("reuse");
    assert_eq!(host_ino(&staged.bundle), first, "reused");
    drop_lock(staged);

    // A tampered staged copy is replaced by a fresh clone of the verified source.
    let final_host = stage
        .join(OFFICIAL_CEF_HOST_APP_NAME)
        .join("Contents/MacOS")
        .join(OFFICIAL_HOST_BIN_NAME);
    fs::write(&final_host, b"tampered").expect("tamper");
    drop(stage_host_bundle(&source, &stage, &check, None).expect("repair"));
    assert_eq!(
        fs::read(&final_host).expect("read"),
        OFFICIAL_HOST_BIN_NAME.as_bytes(),
        "the verified bytes are back"
    );

    // A source that no longer matches the pins never reaches the final path.
    let source_host = source.join("Contents/MacOS").join(OFFICIAL_HOST_BIN_NAME);
    fs::write(&source_host, b"swapped after verification").expect("tamper source");
    fs::write(&final_host, b"tampered again").expect("tamper");
    let before = host_ino(&stage.join(OFFICIAL_CEF_HOST_APP_NAME));
    assert!(matches!(
        stage_host_bundle(&source, &stage, &check, None),
        Err(WebError::Integrity(_))
    ));
    assert_eq!(
        host_ino(&stage.join(OFFICIAL_CEF_HOST_APP_NAME)),
        before,
        "the candidate was refused before the swap"
    );
    assert!(stage_entries(&stage).is_empty(), "and removed");
}

// ---------------------------------------------------------------------------------------------
// Detached spawn
// ---------------------------------------------------------------------------------------------

/// Lists the child's open descriptors, its `HOME` and `CONN_GPUI_CEF_DIR`, then waits.
const PROBE: &str = r#"fds=""; i=0; while [ $i -lt 256 ]; do if [ -e /dev/fd/$i ]; then fds="$fds $i"; fi; i=$((i+1)); done; echo "fds$fds"; echo "home=$HOME"; echo "cef=$CONN_GPUI_CEF_DIR"; echo END; exec sleep 30"#;

#[test]
fn the_host_spawns_detached_with_only_its_descriptors() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    let staged = stage_dev(&source, &stage).expect("stage");
    // Descriptors this process has open must not reach the child.
    let leak = File::open(tmp.path().join("cef")).expect("leak candidate");
    let args: Vec<OsString> = vec!["-c".into(), PROBE.into(), "sh".into()];
    let mut spawned = spawn_detached(
        Path::new("/bin/sh"),
        &args,
        Some(InheritFd {
            fd: staged.lock.as_fd(),
            flag: "--staging-lock-fd",
        }),
    )
    .expect("spawn");
    drop(staged);
    let pid = spawned.child.id();
    let mut lines = Vec::new();
    let mut reader = BufReader::new(&spawned.stdout);
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).expect("read") > 0,
            "child output ended: {lines:?}"
        );
        let line = line.trim_end().to_owned();
        if line == "END" {
            break;
        }
        lines.push(line);
    }
    let fds: Vec<i32> = lines[0]
        .strip_prefix("fds ")
        .expect("fds line")
        .split(' ')
        .map(|fd| fd.parse().expect("fd"))
        .collect();
    assert_eq!(fds.len(), 4, "0, 1, 2 and the lock only: {fds:?}");
    assert_eq!(&fds[..3], &[0, 1, 2], "{fds:?}");
    assert!(fds[3] >= 3, "the lock is above stdio: {fds:?}");
    assert_ne!(fds[3], leak.as_raw_fd(), "not the leak candidate");
    assert_eq!(
        lines[1],
        format!("home={}", std::env::var("HOME").unwrap_or_default()),
        "the environment is inherited"
    );
    assert_eq!(
        lines[2],
        format!(
            "cef={}",
            std::env::var("CONN_GPUI_CEF_DIR").unwrap_or_default()
        ),
        "CONN_GPUI_CEF_DIR too"
    );
    assert_eq!(crate::spawn::session_id(pid), Some(pid), "its own session");
    if let Some(responsible) = crate::spawn::responsible_pid(pid) {
        assert_eq!(responsible, pid, "responsibility disclaimed");
    }
    assert!(
        !staging_lock_is_free(&stage).expect("probe"),
        "the child holds the lock"
    );
    assert_eq!(
        spawned.child.try_wait().expect("try_wait"),
        None,
        "still running"
    );
    spawned.child.kill().expect("kill");
    let status = spawned.child.wait().expect("wait");
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(libc::SIGKILL),
        "killed"
    );
    spawned
        .child
        .kill()
        .expect("a reaped child is never signalled");
    assert!(
        staging_lock_is_free(&stage).expect("probe"),
        "released with the child"
    );
    drop(leak);
}

#[test]
fn an_adopted_lock_must_be_the_staged_one_and_is_close_on_exec() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    let staged = stage_dev(&source, &stage).expect("stage");
    let lock_path = stage.join(STAGING_LOCK_FILE);
    // Standard streams and closed numbers are refused.
    assert!(AdoptedStagingLock::adopt_checked(1, &lock_path).is_err());
    assert!(AdoptedStagingLock::adopt_checked(100_000, &lock_path).is_err());
    // Another file is refused (and stays the caller's).
    let other = tmp.path().join("other.lock");
    let other_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&other)
        .expect("other");
    assert!(AdoptedStagingLock::adopt_checked(other_file.as_raw_fd(), &lock_path).is_err());
    assert!(other_file.metadata().is_ok(), "still open");
    // An unlocked open of the right file is refused: it holds nothing.
    let unlocked = open_lock(&stage).expect("open");
    drop_lock(staged);
    let holder = open_lock(&stage).expect("open");
    flock(holder.as_raw_fd(), libc::LOCK_EX).expect("exclusive");
    assert!(
        AdoptedStagingLock::adopt_checked(unlocked.as_raw_fd(), &lock_path).is_err(),
        "a descriptor without the lock"
    );
    drop_lock(holder);
    drop(unlocked);

    // The inherited shared lock is adopted and marked close-on-exec.
    let staged = stage_dev(&source, &stage).expect("stage");
    let inherited = staged.lock.as_fd().try_clone_to_owned().expect("dup");
    // Keep the duplicate close-on-exec in this parallel binary. The serial host_session
    // suite checks the transition on a descriptor inherited through a real launch.
    drop(staged);
    let raw = std::os::fd::IntoRawFd::into_raw_fd(inherited);
    let adopted = AdoptedStagingLock::adopt_checked(raw, &lock_path).expect("adopt");
    assert_ne!(
        crate::spawn::raw_fd_flags(raw) & libc::FD_CLOEXEC,
        0,
        "close-on-exec after adoption"
    );
    assert!(!staging_lock_is_free(&stage).expect("probe"), "held");
    assert!(
        AdoptedStagingLock::adopt_checked(raw, &lock_path).is_err(),
        "adopted only once"
    );
    drop_lock(adopted);
    assert!(
        staging_lock_is_free(&stage).expect("probe"),
        "released on drop"
    );
}

#[test]
fn the_free_probe_is_read_only_and_a_missing_lock_is_free() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let stage = stage_dir(tmp.path());
    assert!(
        staging_lock_is_free(&stage).expect("missing dir"),
        "nothing there is free"
    );
    assert!(!stage.exists(), "the probe created nothing");
    fs::create_dir_all(&stage).expect("dir");
    mode(&stage, 0o700);
    assert!(staging_lock_is_free(&stage).expect("missing file"));
    assert!(
        !stage.join(STAGING_LOCK_FILE).exists(),
        "no lock file was created (no `O_CREAT`)"
    );
    // A held lock is seen; a symlink in its place is refused, never followed.
    let held = open_lock(&stage).expect("open");
    flock(held.as_raw_fd(), libc::LOCK_SH).expect("share");
    assert!(!staging_lock_is_free(&stage).expect("held"));
    drop_lock(held);
    assert!(staging_lock_is_free(&stage).expect("released"));
    fs::remove_file(stage.join(STAGING_LOCK_FILE)).expect("rm");
    std::os::unix::fs::symlink(tmp.path().join("elsewhere"), stage.join(STAGING_LOCK_FILE))
        .expect("symlink");
    assert!(
        staging_lock_is_free(&stage).is_err(),
        "a symlink is refused"
    );
    assert!(!tmp.path().join("elsewhere").exists(), "and never followed");
}

#[test]
fn the_staged_copy_is_compared_with_its_source_read_only() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    assert!(
        !staged_bundle_matches_source(&source, &stage).expect("nothing staged"),
        "nothing staged matches nothing"
    );
    assert!(!stage.exists(), "and nothing was created");
    let staged = stage_host_bundle(&source, &stage, &StageCheck::Dev, None).expect("stage");
    assert!(staged_bundle_matches_source(&source, &stage).expect("fresh"));
    // Shared with a running host's lock: the check still reads.
    assert!(staged_bundle_matches_source(&source, &stage).expect("shared"));
    drop_lock(staged);
    let before = stage_entries(&stage);
    // The source moves on: its plist, or its executable.
    fs::write(source.join("Contents/Info.plist"), b"<plist>newer</plist>").expect("plist");
    assert!(!staged_bundle_matches_source(&source, &stage).expect("stale plist"));
    fs::write(source.join("Contents/Info.plist"), b"<plist>dev</plist>").expect("plist");
    assert!(staged_bundle_matches_source(&source, &stage).expect("back"));
    let exe = source.join("Contents/MacOS").join(OFFICIAL_HOST_BIN_NAME);
    fs::write(&exe, b"#!/bin/sh\nexit 1\n").expect("exe");
    assert!(!staged_bundle_matches_source(&source, &stage).expect("stale exe"));
    assert_eq!(stage_entries(&stage), before, "nothing staged or pruned");
    // A replacement under way (`LOCK_EX`) is not settled.
    let exclusive = open_lock(&stage).expect("open");
    flock(exclusive.as_raw_fd(), libc::LOCK_EX).expect("exclusive");
    fs::write(&exe, b"#!/bin/sh\nexit 0\n").expect("exe");
    assert!(!staged_bundle_matches_source(&source, &stage).expect("exclusive"));
    drop_lock(exclusive);
    assert!(staged_bundle_matches_source(&source, &stage).expect("settled"));
    // A hardlinked staged file is not a match.
    let staged_exe = stage
        .join(OFFICIAL_CEF_HOST_APP_NAME)
        .join("Contents/MacOS")
        .join(OFFICIAL_HOST_BIN_NAME);
    fs::hard_link(&staged_exe, tmp.path().join("extra-link")).expect("hardlink");
    assert!(!staged_bundle_matches_source(&source, &stage).expect("hardlinked"));
}

#[test]
fn a_busy_staging_lock_is_contention_and_other_failures_are_not() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let source = dev_source(tmp.path());
    let stage = stage_dir(tmp.path());
    let first = stage_host_bundle(&source, &stage, &StageCheck::Dev, None).expect("stage");
    fs::write(source.join("Contents/Info.plist"), b"<plist>newer</plist>").expect("plist");
    let err = stage_host_bundle(&source, &stage, &StageCheck::Dev, None).expect_err("busy");
    assert!(is_contention(&err), "{err}");
    drop(first);
    assert!(!is_contention(&WebError::Runtime("other".into())));
    assert!(!is_contention(&WebError::Integrity(
        "staging lock busy: x".into()
    )));
}
