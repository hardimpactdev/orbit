use super::*;
use std::os::unix::fs::symlink;

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).expect("meta").mode() & 0o7777
}

/// The names in `dir`, sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn euid() -> u32 {
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    unsafe { libc::geteuid() }
}

#[test]
fn a_secret_replaces_a_readable_file_as_a_new_private_inode() {
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("seal.key");
    fs::write(&dest, b"old").expect("seed");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).expect("chmod");
    let old_inode = fs::metadata(&dest).expect("meta").ino();

    publish_file(&dest, b"secret", 0o600).expect("publish");

    assert_eq!(fs::read(&dest).expect("read"), b"secret");
    assert_eq!(mode_of(&dest), 0o600);
    // The secret never went into the old, readable inode.
    assert_ne!(fs::metadata(&dest).expect("meta").ino(), old_inode);
    assert_eq!(names(dir.path()), ["seal.key"]);
}

#[test]
fn the_scratch_file_is_born_private_and_empty() {
    let dir = tempfile::tempdir().expect("scratch");
    let (path, file) = exclusive(&dir.path().join("apps.json")).expect("create");
    let meta = file.metadata().expect("meta");
    // Created 0600 before any byte or final mode, so a wider final mode is never set on secret bytes early.
    assert_eq!(meta.mode() & 0o777, 0o600);
    assert_eq!(meta.len(), 0);
    assert!(path.starts_with(dir.path()));
}

#[test]
fn the_final_mode_ignores_the_umask() {
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("unit.service");
    publish_file(&dest, b"[Unit]\n", 0o644).expect("publish");
    assert_eq!(mode_of(&dest), 0o644);
    publish_file(&dest, b"[Unit]\n", 0o640).expect("publish");
    assert_eq!(mode_of(&dest), 0o640);
}

#[test]
fn a_symlink_at_the_destination_is_replaced_never_followed() {
    let dir = tempfile::tempdir().expect("scratch");
    let victim = dir.path().join("victim");
    fs::write(&victim, b"untouched").expect("seed");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).expect("chmod");
    let dest = dir.path().join("pki.json");
    symlink(&victim, &dest).expect("link");

    publish_file(&dest, b"key", 0o600).expect("publish");

    assert!(fs::symlink_metadata(&dest).expect("meta").is_file());
    assert_eq!(fs::read(&dest).expect("read"), b"key");
    assert_eq!(fs::read(&victim).expect("read"), b"untouched");
    assert_eq!(mode_of(&victim), 0o644);
}

#[test]
fn a_symlink_with_the_same_content_is_not_an_unchanged_file() {
    let dir = tempfile::tempdir().expect("scratch");
    let victim = dir.path().join("victim");
    fs::write(&victim, b"same").expect("seed");
    fs::set_permissions(&victim, fs::Permissions::from_mode(0o644)).expect("chmod");
    let dest = dir.path().join("wg0.conf");
    symlink(&victim, &dest).expect("link");

    assert!(publish_file_if_changed(&dest, b"same", 0o600).expect("publish"));

    assert!(fs::symlink_metadata(&dest).expect("meta").is_file());
    assert_eq!(mode_of(&dest), 0o600);
    // Neither the content check nor the mode fix went through the link.
    assert_eq!(mode_of(&victim), 0o644);
}

#[test]
fn a_symlink_at_a_scratch_name_is_skipped_never_written_through() {
    let dir = tempfile::tempdir().expect("scratch");
    let victim = dir.path().join("victim");
    fs::write(&victim, b"untouched").expect("seed");
    let planted = dir.path().join(".dest.planted.tmp");
    symlink(&victim, &planted).expect("link");
    let free = dir.path().join(".dest.free.tmp");
    let mut queue = vec![free.clone(), planted.clone()];

    let (path, mut file) = exclusive_among(|| queue.pop().expect("a name")).expect("create");
    file.write_all(b"evil").expect("write");

    assert_eq!(path, free);
    assert_eq!(fs::read(&victim).expect("read"), b"untouched");
    assert!(fs::symlink_metadata(&planted).expect("meta").is_symlink());
}

#[test]
fn a_failed_rename_keeps_the_old_file_and_leaves_no_scratch() {
    let dir = tempfile::tempdir().expect("scratch");
    // rename(2) cannot put a file over a folder that holds something.
    let dest = dir.path().join("journal");
    fs::create_dir(&dest).expect("folder");
    fs::write(dest.join("entry"), b"kept").expect("seed");

    assert!(publish_file(&dest, b"new", 0o600).is_err());

    assert_eq!(fs::read(dest.join("entry")).expect("read"), b"kept");
    assert_eq!(names(dir.path()), ["journal"]);
}

#[test]
fn a_failure_before_the_rename_keeps_the_old_file_and_leaves_no_scratch() {
    if euid() == 0 {
        return; // root may chown to any user, so the failure cannot be provoked.
    }
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("nats.nkey");
    fs::write(&dest, b"identity").expect("seed");

    let error = Publish::new(0o600)
        .owner(0, 0)
        .write(&dest, b"replacement")
        .expect_err("an unprivileged chown to root fails");

    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    assert_eq!(fs::read(&dest).expect("read"), b"identity");
    assert_eq!(names(dir.path()), ["nats.nkey"]);
}

#[test]
fn the_cleanup_never_removes_a_file_that_took_the_scratch_name() {
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("state.json");
    let scratch = Scratch::create(&dest, b"mine", &Publish::new(0o600)).expect("create");
    let path = scratch.path.clone();
    fs::remove_file(&path).expect("unlink");
    fs::write(&path, b"someone else's").expect("replace");

    drop(scratch);

    assert_eq!(fs::read(&path).expect("read"), b"someone else's");
}

#[test]
fn a_missing_parent_is_made_private_only_when_asked() {
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("state/sub/seal.key");

    assert_eq!(
        Publish::new(0o600)
            .write(&dest, b"k")
            .expect_err("no folder")
            .kind(),
        io::ErrorKind::NotFound
    );
    publish_file(&dest, b"k", 0o600).expect("publish");

    assert_eq!(mode_of(&dir.path().join("state")), 0o700);
    assert_eq!(mode_of(&dir.path().join("state/sub")), 0o700);
    assert_eq!(fs::read(&dest).expect("read"), b"k");
}

#[test]
fn an_unchanged_file_is_left_alone_but_its_mode_is_corrected() {
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("wg0.conf");
    fs::write(&dest, b"same").expect("seed");
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o644)).expect("chmod");
    let inode = fs::metadata(&dest).expect("meta").ino();

    assert!(!publish_file_if_changed(&dest, b"same", 0o600).expect("publish"));
    assert_eq!(fs::metadata(&dest).expect("meta").ino(), inode);
    assert_eq!(mode_of(&dest), 0o600);

    assert!(publish_file_if_changed(&dest, b"different", 0o600).expect("publish"));
    assert_eq!(fs::read(&dest).expect("read"), b"different");
    assert!(!publish_file_if_changed(&dest, b"different", 0o600).expect("publish"));
    assert_eq!(names(dir.path()), ["wg0.conf"]);
}

#[test]
fn no_replace_makes_a_file_once_and_never_overwrites_or_follows() {
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("seal.key");
    let once = Publish::new(0o600).no_replace();

    once.write(&dest, b"first").expect("make");
    let error = once.write(&dest, b"second").expect_err("exists");
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(&dest).expect("read"), b"first");
    assert_eq!(mode_of(&dest), 0o600);

    let dangling = dir.path().join("dangling");
    let target = dir.path().join("target");
    symlink(&target, &dangling).expect("link");
    assert!(once.write(&dangling, b"x").is_err());
    assert!(!target.exists());

    assert_eq!(names(dir.path()), ["dangling", "seal.key"]);
}

#[test]
fn a_bare_file_name_publishes_into_the_working_folder() {
    assert_eq!(
        folder(Path::new("apps.json")).expect("folder"),
        Path::new(".")
    );
    assert!(folder(Path::new("/")).is_err());
}

#[test]
fn parallel_writers_never_publish_a_part() {
    let dir = tempfile::tempdir().expect("scratch");
    let dest = dir.path().join("snapshot.json");
    let bodies: Vec<Vec<u8>> = (0..8u8).map(|n| vec![b'a' + n; 64 * 1024]).collect();
    std::thread::scope(|scope| {
        for body in &bodies {
            let dest = &dest;
            scope.spawn(move || publish_file(dest, body, 0o600).expect("publish"));
        }
    });
    let content = fs::read(&dest).expect("read");
    assert!(bodies.contains(&content), "a whole body won");
    assert_eq!(names(dir.path()), ["snapshot.json"]);
}
