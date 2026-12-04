use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{lchown, MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{
    archive_checkout_read, archive_pack, archive_unpack, archive_unpack_new, Interrupt, ReplaceBeforePublish,
    RewriteDuringRead, SwapAcquire, SwapAncestor, SwapArchive,
};
use crate::{sha256, Failure, System};

/// A scratch root. Archive unpack runs no command and reads no blob.
struct Root(tempfile::TempDir);

impl System for Root {
    fn root(&self) -> &Path {
        self.0.path()
    }

    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("archive.unpack ran {argv:?}"))
    }

    fn status(&self, _: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("archive.unpack ran {argv:?}"))
    }

    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("archive.unpack ran {argv:?}"))
    }

    fn run_clean(&self, _: std::time::Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("archive.unpack ran {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("archive.unpack read blob {sha256}"))
    }

    fn user(&self, name: &str) -> Result<u32, String> {
        (name == "fixture")
            .then(|| rustix::process::geteuid().as_raw())
            .ok_or_else(|| "unexpected user".into())
    }

    fn group(&self, name: &str) -> Result<u32, String> {
        (name == "fixture")
            .then(|| rustix::process::getegid().as_raw())
            .ok_or_else(|| "unexpected group".into())
    }
}

fn root() -> Root {
    Root(tempfile::tempdir().expect("a scratch root"))
}

fn write_file(root: &Root, path: &str, bytes: &[u8]) {
    let dest = root.path(path);
    fs::create_dir_all(dest.parent().expect("a parent")).expect("parent");
    fs::write(&dest, bytes).expect("write");
}

fn text(root: &Root, path: &str) -> String {
    fs::read_to_string(root.path(path)).expect("read")
}

fn inode(root: &Root, path: &str) -> u64 {
    fs::symlink_metadata(root.path(path)).expect("meta").ino()
}

fn mode(root: &Root, path: &str) -> u32 {
    fs::symlink_metadata(root.path(path)).expect("meta").mode() & 0o777
}

fn names(root: &Root, path: &str) -> Vec<String> {
    let mut listed = fs::read_dir(root.path(path))
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect::<Vec<_>>();
    listed.sort();
    listed
}

fn order(archive: &str, digest: &str, destination: &str, format: &str) -> Value {
    json!({"archive": archive, "sha256": digest, "destination": destination, "format": format})
}

fn code(result: Result<u32, Failure>) -> String {
    result.expect_err("a refusal").code.to_owned()
}

fn full_mode(root: &Root, path: &str) -> u32 {
    fs::symlink_metadata(root.path(path)).expect("meta").mode() & 0o7777
}

fn hidden(root: &Root, path: &str) -> Vec<String> {
    names(root, path)
        .into_iter()
        .filter(|name| name.starts_with('.'))
        .collect()
}

fn other_gid() -> u32 {
    let current = rustix::process::getegid().as_raw();
    let status = fs::read_to_string("/proc/self/status").expect("status");
    let groups = status
        .lines()
        .find_map(|line| line.strip_prefix("Groups:"))
        .expect("groups");
    groups
        .split_whitespace()
        .map(|text| text.parse::<u32>().expect("gid"))
        .find(|gid| *gid != current)
        .expect("a second group")
}

fn link_member(builder: &mut tar::Builder<&mut Vec<u8>>, path: &str, target: &str) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_path(path).expect("path");
    header.set_link_name(target).expect("link");
    header.set_size(0);
    header.set_mode(0o777);
    header.set_cksum();
    builder.append(&header, io::empty()).expect("symlink");
}

fn dir_member(builder: &mut tar::Builder<&mut Vec<u8>>, path: &str, mode: u32) {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Directory);
    header.set_path(path).expect("path");
    header.set_size(0);
    header.set_mode(mode);
    header.set_cksum();
    builder.append(&header, io::empty()).expect("dir");
}

/// A release-shaped archive: a directory, a file, a symlink back inside, and a hard link.
fn release(format: &str) -> (Vec<u8>, String) {
    let mut raw = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut raw);
        let mut dir = tar::Header::new_gnu();
        dir.set_entry_type(tar::EntryType::Directory);
        dir.set_path("sub").expect("path");
        dir.set_size(0);
        dir.set_mode(0o700);
        dir.set_cksum();
        builder.append(&dir, io::empty()).expect("dir");
        append_file(&mut builder, "file", b"one\n", 0o644);
        append_file(&mut builder, "sub/nested", b"two\n", 0o640);
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_path("sub/up").expect("path");
        link.set_link_name("../file").expect("link");
        link.set_size(0);
        link.set_mode(0o777);
        link.set_cksum();
        builder.append(&link, io::empty()).expect("symlink");
        let mut hard = tar::Header::new_gnu();
        hard.set_entry_type(tar::EntryType::Link);
        hard.set_path("alias").expect("path");
        hard.set_link_name("file").expect("link");
        hard.set_size(0);
        hard.set_mode(0o644);
        hard.set_cksum();
        builder.append(&hard, io::empty()).expect("hard link");
        builder.finish().expect("finish");
    }
    let bytes = if format == "tar.gz" { gzip(&raw) } else { raw };
    let digest = sha256(&bytes);
    (bytes, digest)
}

fn append_file(builder: &mut tar::Builder<&mut Vec<u8>>, path: &str, bytes: &[u8], mode: u32) {
    let mut header = tar::Header::new_gnu();
    header.set_path(path).expect("path");
    header.set_size(u64::try_from(bytes.len()).expect("size"));
    header.set_mode(mode);
    header.set_cksum();
    builder.append(&header, bytes).expect("file");
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).expect("gzip");
    encoder.finish().expect("gzip")
}

/// One ustar member, including names the tar builder would rewrite, plus the end blocks.
fn ustar(name: &str, typeflag: u8, link: &str, body: &[u8]) -> Vec<u8> {
    assert!(
        name.len() < 100 && link.len() < 100,
        "the name and the link fit one ustar header"
    );
    let mut header = [0u8; 512];
    header[..name.len()].copy_from_slice(name.as_bytes());
    put_octal(&mut header, 100, 8, 0o644);
    put_octal(&mut header, 108, 8, 0);
    put_octal(&mut header, 116, 8, 0);
    put_octal(
        &mut header,
        124,
        12,
        u64::try_from(body.len()).expect("size"),
    );
    put_octal(&mut header, 136, 12, 0);
    header[156] = typeflag;
    header[157..157 + link.len()].copy_from_slice(link.as_bytes());
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    header[148..156].fill(b' ');
    let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
    let checksum = format!("{sum:06o}\0 ");
    header[148..156].copy_from_slice(checksum.as_bytes());
    let mut out = header.to_vec();
    out.extend_from_slice(body);
    let pad = (512 - (body.len() % 512)) % 512;
    out.extend(std::iter::repeat_n(0u8, pad));
    out.extend_from_slice(&[0u8; 1024]);
    out
}

fn put_octal(header: &mut [u8], at: usize, width: usize, value: u64) {
    let digits = format!("{value:0width$o}", width = width - 1);
    header[at..at + width - 1].copy_from_slice(digits.as_bytes());
    header[at + width - 1] = 0;
}

fn flipped(digest: &str) -> String {
    let mut chars: Vec<char> = digest.chars().collect();
    let last = chars.len() - 1;
    chars[last] = if chars[last] == 'a' { 'b' } else { 'a' };
    chars.into_iter().collect()
}

#[test]
fn a_good_archive_unpacks_and_a_repeat_changes_nothing() {
    for format in ["tar", "tar.gz"] {
        let root = root();
        fs::create_dir_all(root.path("/work")).expect("parent");
        let (bytes, digest) = release(format);
        write_file(&root, "/work/release.tar", &bytes);
        let input = order("/work/release.tar", &digest, "/work/dest", format);
        assert_eq!(archive_unpack(&root, &input).expect(format), 1, "{format}");
        assert_eq!(text(&root, "/work/dest/file"), "one\n");
        assert_eq!(text(&root, "/work/dest/sub/nested"), "two\n");
        assert_eq!(mode(&root, "/work/dest/sub"), 0o700, "{format}");
        assert_eq!(mode(&root, "/work/dest/sub/nested"), 0o640, "{format}");
        assert_eq!(mode(&root, "/work/dest"), 0o755, "{format}");
        assert_eq!(
            fs::read_link(root.path("/work/dest/sub/up")).expect("link"),
            Path::new("../file")
        );
        assert_eq!(
            inode(&root, "/work/dest/alias"),
            inode(&root, "/work/dest/file"),
            "{format}"
        );
        let dir = inode(&root, "/work/dest");
        let file = inode(&root, "/work/dest/file");
        assert_eq!(
            archive_unpack(&root, &input).expect("repeat"),
            0,
            "{format}"
        );
        assert_eq!(inode(&root, "/work/dest"), dir, "{format}");
        assert_eq!(inode(&root, "/work/dest/file"), file, "{format}");
        assert_eq!(text(&root, "/work/dest/file"), "one\n");
        assert!(
            names(&root, "/work")
                .iter()
                .all(|name| !name.starts_with('.')),
            "{format} left a stage"
        );
    }
}

#[test]
fn a_bad_digest_writes_nothing() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let before = inode(&root, "/work/dest/keep");
    let input = order("/work/release.tar", &flipped(&digest), "/work/dest", "tar");
    assert_eq!(
        code(archive_unpack(&root, &input)),
        "archive.digest_mismatch"
    );
    assert_eq!(text(&root, "/work/dest/keep"), "stay");
    assert_eq!(inode(&root, "/work/dest/keep"), before);
    assert_eq!(names(&root, "/work/dest"), vec!["keep".to_owned()]);
    assert_eq!(
        fs::read(root.path("/work/release.tar")).expect("archive"),
        bytes
    );
    assert!(names(&root, "/work")
        .iter()
        .all(|name| !name.starts_with('.')));
}

#[test]
fn an_entry_outside_the_destination_is_refused_and_the_prior_tree_stays() {
    let outside =
        Path::new(&format!("/tmp/archive-unpack-abs-{}", std::process::id())).to_path_buf();
    let _ = fs::remove_file(&outside);
    let absolute = outside.to_string_lossy().into_owned();
    let cases = [
        {
            let mut bad = ustar("good.txt", b'0', "", b"kept");
            let escape = ustar("../outside", b'0', "", b"x");
            // Two members: drop the first end blocks, then the escaping member with its own end.
            bad.truncate(bad.len() - 1024);
            bad.extend_from_slice(&escape);
            bad
        },
        ustar("../outside", b'0', "", b"x"),
        ustar(&absolute, b'0', "", b"x"),
        ustar("escape", b'2', "../outside", b""),
        ustar("escape", b'2', "/etc/passwd", b""),
        ustar("sub/escape", b'2', "../../outside", b""),
        ustar("escape", b'1', "../outside", b""),
    ];
    for (index, bytes) in cases.iter().enumerate() {
        let root = root();
        fs::create_dir_all(root.path("/work/dest")).expect("dest");
        write_file(&root, "/work/dest/keep", b"stay");
        write_file(&root, "/work/bad.tar", bytes);
        let digest = sha256(bytes);
        let before = inode(&root, "/work/dest/keep");
        let input = order("/work/bad.tar", &digest, "/work/dest", "tar");
        assert_eq!(
            code(archive_unpack(&root, &input)),
            "archive.entry_refused",
            "case {index}"
        );
        assert_eq!(text(&root, "/work/dest/keep"), "stay", "case {index}");
        assert_eq!(inode(&root, "/work/dest/keep"), before, "case {index}");
        assert_eq!(
            names(&root, "/work/dest"),
            vec!["keep".to_owned()],
            "case {index}"
        );
        assert!(!root.path("/work/outside").exists(), "case {index}");
        assert!(!outside.exists(), "case {index}");
        assert!(
            names(&root, "/work")
                .iter()
                .all(|name| !name.starts_with('.')),
            "case {index}"
        );
    }
    let _ = fs::remove_file(&outside);
}

#[test]
fn an_interrupted_stage_leaves_the_prior_tree() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let (bytes, digest) = release("tar.gz");
    write_file(&root, "/work/release.tar.gz", &bytes);
    let before = inode(&root, "/work/dest");
    let file = inode(&root, "/work/dest/keep");
    let _guard = Interrupt::after(1);
    let input = order("/work/release.tar.gz", &digest, "/work/dest", "tar.gz");
    assert_eq!(code(archive_unpack(&root, &input)), "archive.unpack_failed");
    assert_eq!(inode(&root, "/work/dest"), before);
    assert_eq!(inode(&root, "/work/dest/keep"), file);
    assert_eq!(text(&root, "/work/dest/keep"), "stay");
    assert_eq!(names(&root, "/work/dest"), vec!["keep".to_owned()]);
    assert!(
        names(&root, "/work")
            .iter()
            .all(|name| !name.starts_with('.')),
        "the stage was left behind"
    );
}

#[test]
fn a_different_archive_replaces_the_tree_and_a_link_at_the_destination_stays() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (first, first_digest) = release("tar");
    write_file(&root, "/work/first.tar", &first);
    let input = order("/work/first.tar", &first_digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &input).expect("first"), 1);
    let second = ustar("other.txt", b'0', "", b"next\n");
    let second_digest = sha256(&second);
    write_file(&root, "/work/second.tar", &second);
    let replace = order("/work/second.tar", &second_digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &replace).expect("replace"), 1);
    assert_eq!(text(&root, "/work/dest/other.txt"), "next\n");
    assert!(!root.path("/work/dest/file").exists());
    assert_eq!(archive_unpack(&root, &replace).expect("repeat"), 0);

    let real = root.path("/work/real");
    fs::create_dir_all(&real).expect("real");
    fs::write(real.join("keep"), b"stay").expect("keep");
    std::os::unix::fs::symlink("real", root.path("/work/link")).expect("symlink");
    let linked = order("/work/second.tar", &second_digest, "/work/link", "tar");
    assert_eq!(
        code(archive_unpack(&root, &linked)),
        "archive.unpack_failed"
    );
    assert_eq!(fs::read_to_string(real.join("keep")).expect("keep"), "stay");
    assert!(fs::symlink_metadata(root.path("/work/link"))
        .expect("link")
        .file_type()
        .is_symlink());
}

#[test]
fn a_refused_input_writes_nothing() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let refused = [
        json!({"archive": "work/release.tar", "sha256": digest, "destination": "/work/dest", "format": "tar"}),
        json!({"archive": "/work/release.tar", "sha256": digest.to_uppercase(), "destination": "/work/dest", "format": "tar"}),
        json!({"archive": "/work/release.tar", "sha256": digest, "destination": "/work/dest", "format": "zip"}),
        json!({"archive": "/work/dest/release.tar", "sha256": digest, "destination": "/work/dest", "format": "tar"}),
        json!({"archive": "/work/release.tar", "sha256": digest, "destination": "/work/dest", "format": "tar", "url": "https://example.test/a.tar"}),
        json!({"sha256": digest, "destination": "/work/dest", "format": "tar"}),
    ];
    for input in &refused {
        assert_eq!(
            code(archive_unpack(&root, input)),
            "host.input_invalid",
            "{input}"
        );
    }
    assert_eq!(names(&root, "/work/dest"), vec!["keep".to_owned()]);
}

#[test]
fn the_manifest_is_read_from_the_snapshot_after_the_archive_changes() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let swapped = ustar("other.txt", b'0', "", b"swapped\n");
    let _guard = SwapArchive::after_snapshot(&root.path("/work/release.tar"), &swapped);
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &input).expect("snapshot"), 1);
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
    assert!(!root.path("/work/dest/other.txt").exists());
    assert_eq!(
        fs::read(root.path("/work/release.tar")).expect("archive"),
        swapped
    );
    assert_eq!(hidden(&root, "/work"), Vec::<String>::new());
}

#[test]
fn an_archive_inside_the_destination_through_an_alias_is_refused() {
    for (archive, destination) in [
        ("/work/current/app/pkg.tar", "/work/releases/app"),
        ("/work/releases/app/pkg.tar", "/work/current/app"),
    ] {
        let root = root();
        fs::create_dir_all(root.path("/work/releases/app")).expect("dest");
        fs::write(root.path("/work/releases/app/keep"), b"stay").expect("keep");
        let (bytes, digest) = release("tar");
        fs::write(root.path("/work/releases/app/pkg.tar"), &bytes).expect("archive");
        std::os::unix::fs::symlink("releases", root.path("/work/current")).expect("alias");
        let input = order(archive, &digest, destination, "tar");
        assert_eq!(
            code(archive_unpack(&root, &input)),
            "host.input_invalid",
            "{archive} -> {destination}"
        );
        assert_eq!(
            fs::read(root.path("/work/releases/app/pkg.tar")).expect("archive"),
            bytes,
            "{archive}"
        );
        assert_eq!(
            fs::read(root.path("/work/releases/app/keep")).expect("keep"),
            b"stay",
            "{archive}"
        );
        assert_eq!(
            names(&root, "/work/releases/app"),
            vec!["keep".to_owned(), "pkg.tar".to_owned()],
            "{archive}"
        );
    }
}

#[test]
fn an_unreadable_drift_does_not_block_replacement() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &input).expect("first"), 1);
    let secret = root.path("/work/dest/secret");
    fs::write(&secret, b"do not read").expect("secret");
    fs::set_permissions(&secret, fs::Permissions::from_mode(0o000)).expect("mode");
    assert_eq!(archive_unpack(&root, &input).expect("replace"), 1);
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
    assert!(!secret.exists());
}

#[test]
fn an_unreadable_expected_file_is_replaced_from_its_mode() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let again = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &again).expect("first"), 1);
    fs::set_permissions(
        root.path("/work/dest/file"),
        fs::Permissions::from_mode(0o000),
    )
    .expect("mode");
    assert_eq!(archive_unpack(&root, &again).expect("replace"), 1);
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
    assert_eq!(full_mode(&root, "/work/dest/file"), 0o644);
}

#[test]
fn a_failed_read_back_restores_the_previous_tree() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let directory = inode(&root, "/work/dest");
    let file = inode(&root, "/work/dest/keep");
    let _guard = Interrupt::before_commit();
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(code(archive_unpack(&root, &input)), "archive.unpack_failed");
    assert_eq!(inode(&root, "/work/dest"), directory);
    assert_eq!(inode(&root, "/work/dest/keep"), file);
    assert_eq!(text(&root, "/work/dest/keep"), "stay");
    assert!(!root.path("/work/dest/file").exists());
    assert_eq!(hidden(&root, "/work"), Vec::<String>::new());
}

#[test]
fn a_failed_reverse_exchange_keeps_the_previous_tree() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let directory = inode(&root, "/work/dest");
    let file = inode(&root, "/work/dest/keep");
    let _guard = Interrupt::reverse_exchange();
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    let failure = archive_unpack(&root, &input).expect_err("the exchange back fails");
    assert_eq!(failure.code, "archive.restore_failed");
    assert!(
        failure.detail.contains("the previous tree remains at"),
        "{}",
        failure.detail
    );
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
    assert!(!root.path("/work/dest/keep").exists());
    let left = hidden(&root, "/work");
    assert_eq!(
        left.len(),
        1,
        "the recovery copy stays beside the destination"
    );
    let saved = root.path("/work").join(&left[0]);
    assert_eq!(
        fs::read_to_string(saved.join("keep")).expect("keep"),
        "stay"
    );
    assert_eq!(
        fs::symlink_metadata(&saved).expect("saved").ino(),
        directory
    );
    assert_eq!(
        fs::symlink_metadata(saved.join("keep"))
            .expect("file")
            .ino(),
        file
    );
    assert!(failure.detail.contains(&left[0]), "{}", failure.detail);
}

#[test]
fn a_failed_read_back_on_create_removes_the_new_tree() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let _guard = Interrupt::before_commit();
    let create = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(
        code(archive_unpack(&root, &create)),
        "archive.unpack_failed"
    );
    assert!(!root.path("/work/dest").exists());
    assert_eq!(hidden(&root, "/work"), Vec::<String>::new());
}

#[test]
fn cleanup_after_commit_is_reported_separately() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let _guard = Interrupt::during_cleanup();
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(
        code(archive_unpack(&root, &input)),
        "archive.cleanup_failed"
    );
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
    assert!(!root.path("/work/dest/keep").exists());
    let left = hidden(&root, "/work");
    assert_eq!(
        left.len(),
        1,
        "the previous tree stays beside the destination"
    );
    assert_eq!(
        fs::read_to_string(root.path("/work").join(&left[0]).join("keep")).expect("keep"),
        "stay"
    );
}

#[test]
fn a_symlink_chain_is_resolved_inside_the_manifest() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let mut raw = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut raw);
        dir_member(&mut builder, "sub", 0o755);
        link_member(&mut builder, "sub/foo", "..");
        link_member(&mut builder, "link", "sub/foo/../../outside");
        builder.finish().expect("finish");
    }
    write_file(&root, "/work/escape.tar", &raw);
    let digest = sha256(&raw);
    let input = order("/work/escape.tar", &digest, "/work/dest", "tar");
    assert_eq!(code(archive_unpack(&root, &input)), "archive.entry_refused");
    assert_eq!(text(&root, "/work/dest/keep"), "stay");
    assert!(!root.path("/work/dest/link").exists());

    let mut cycle = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut cycle);
        link_member(&mut builder, "a", "b");
        link_member(&mut builder, "b", "a");
        builder.finish().expect("finish");
    }
    write_file(&root, "/work/cycle.tar", &cycle);
    let cycle_digest = sha256(&cycle);
    let cycled = order("/work/cycle.tar", &cycle_digest, "/work/dest", "tar");
    assert_eq!(
        code(archive_unpack(&root, &cycled)),
        "archive.entry_refused"
    );
    assert_eq!(names(&root, "/work/dest"), vec!["keep".to_owned()]);
}

#[test]
fn a_symlink_chain_that_stays_inside_is_unpacked() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let mut inside = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut inside);
        append_file(&mut builder, "file", b"in\n", 0o644);
        dir_member(&mut builder, "sub", 0o755);
        link_member(&mut builder, "sub/foo", "..");
        link_member(&mut builder, "link", "sub/foo/file");
        builder.finish().expect("finish");
    }
    write_file(&root, "/work/inside.tar", &inside);
    let inside_digest = sha256(&inside);
    let admitted = order("/work/inside.tar", &inside_digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &admitted).expect("inside"), 1);
    assert_eq!(text(&root, "/work/dest/file"), "in\n");
    assert_eq!(
        fs::read_link(root.path("/work/dest/link")).expect("link"),
        Path::new("sub/foo/file")
    );
    assert_eq!(
        fs::read_link(root.path("/work/dest/sub/foo")).expect("foo"),
        Path::new("..")
    );
}

#[test]
fn a_flat_manifest_is_checked_without_scanning_every_earlier_path() {
    let started = Instant::now();
    super::finish_files(40_000).expect("flat manifest");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(5),
        "a flat manifest took {elapsed:?}"
    );
}

#[test]
fn a_file_that_contains_a_child_path_is_refused() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    write_file(&root, "/work/dest/keep", b"stay");
    let mut bytes = ustar("file", b'0', "", b"x");
    bytes.truncate(bytes.len() - 1024);
    bytes.extend_from_slice(&ustar("file/child", b'0', "", b"y"));
    write_file(&root, "/work/bad.tar", &bytes);
    let digest = sha256(&bytes);
    let input = order("/work/bad.tar", &digest, "/work/dest", "tar");
    assert_eq!(code(archive_unpack(&root, &input)), "archive.entry_refused");
    assert_eq!(text(&root, "/work/dest/keep"), "stay");
    assert_eq!(names(&root, "/work/dest"), vec!["keep".to_owned()]);
}

#[test]
fn replay_requires_the_installed_owner_and_full_mode() {
    let gid = rustix::process::getegid().as_raw();
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &input).expect("first"), 1);

    fs::set_permissions(
        root.path("/work/dest/file"),
        fs::Permissions::from_mode(0o4644),
    )
    .expect("setuid");
    assert_eq!(archive_unpack(&root, &input).expect("setuid"), 1);
    assert_eq!(full_mode(&root, "/work/dest/file"), 0o644);
    assert_eq!(archive_unpack(&root, &input).expect("setuid repeat"), 0);

    fs::set_permissions(root.path("/work/dest"), fs::Permissions::from_mode(0o700)).expect("root");
    assert_eq!(archive_unpack(&root, &input).expect("root mode"), 1);
    assert_eq!(full_mode(&root, "/work/dest"), 0o755);
    assert_eq!(archive_unpack(&root, &input).expect("root repeat"), 0);

    let uid = fs::symlink_metadata(root.path("/work/dest/file"))
        .expect("meta")
        .uid();
    lchown(root.path("/work/dest/file"), Some(uid), Some(other_gid())).expect("chgrp");
    assert_ne!(
        fs::symlink_metadata(root.path("/work/dest/file"))
            .expect("meta")
            .gid(),
        gid
    );
    assert_eq!(archive_unpack(&root, &input).expect("owner"), 1);
    assert_eq!(
        fs::symlink_metadata(root.path("/work/dest/file"))
            .expect("meta")
            .gid(),
        gid
    );
    assert_eq!(archive_unpack(&root, &input).expect("owner repeat"), 0);

    lchown(root.path("/work/dest/sub/up"), Some(uid), Some(other_gid())).expect("link");
    assert_eq!(archive_unpack(&root, &input).expect("link owner"), 1);
    assert_eq!(
        fs::symlink_metadata(root.path("/work/dest/sub/up"))
            .expect("link")
            .gid(),
        gid
    );
}

#[test]
fn a_longer_file_is_rejected_before_it_is_hashed() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &input).expect("first"), 1);
    let grown = fs::OpenOptions::new()
        .write(true)
        .open(root.path("/work/dest/file"))
        .expect("open");
    grown.set_len(8 * 1024 * 1024).expect("grow");
    drop(grown);
    super::reset_hashed();
    assert_eq!(archive_unpack(&root, &input).expect("replace"), 1);
    assert!(
        super::hashed_bytes() < 1024 * 1024,
        "hashed {} bytes of a longer file",
        super::hashed_bytes()
    );
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
    assert_eq!(
        fs::metadata(root.path("/work/dest/file"))
            .expect("meta")
            .len(),
        4
    );
}

#[test]
fn a_same_length_change_is_hashed_and_replaced() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let input = order("/work/release.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &input).expect("first"), 1);
    fs::write(root.path("/work/dest/file"), b"xxxx").expect("drift");
    super::reset_hashed();
    assert_eq!(archive_unpack(&root, &input).expect("replace"), 1);
    assert!(
        super::hashed_bytes() > 0,
        "the same-length file was not hashed"
    );
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
}

#[test]
fn a_size_mismatch_does_not_hash_the_opened_file() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let path = root.path("/work/file");
    fs::write(&path, b"abcdefghij").expect("write");
    super::reset_hashed();
    assert_eq!(super::file_digest(&path, 4).expect("digest"), None);
    assert_eq!(super::hashed_bytes(), 0);
}

#[test]
fn the_opened_file_is_hashed_only_up_to_its_expected_length() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let path = root.path("/work/file");
    fs::write(&path, b"abcdefghij").expect("write");
    let mut file = fs::File::open(&path).expect("open");
    super::reset_hashed();
    let digest = super::hash_bounded(&mut file, 4).expect("hash");
    assert_eq!(digest, sha256(b"abcd"));
    assert_ne!(digest, sha256(b"abcdefghij"));
    assert_eq!(super::hashed_bytes(), 4);
}

#[test]
fn an_unresolved_bind_is_not_treated_as_disjoint() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    fs::create_dir_all(root.path("/work/alias")).expect("alias");
    fs::write(root.path("/work/alias/pkg.tar"), b"x").expect("archive");
    let (archive_dir, _, archive_path) =
        super::open_parent(&root.path("/work/alias/pkg.tar")).expect("archive");
    let (dest_dir, dest_name, dest_path) =
        super::open_parent(&root.path("/work/dest")).expect("destination");
    let mounts = vec![super::Mount {
        id: 2,
        device: "9:9".to_owned(),
        root: Path::new("/hidden/nested").to_path_buf(),
        point: archive_path.parent().expect("parent").to_path_buf(),
    }];
    let failure = super::prove_disjoint(
        &archive_path,
        &dest_path,
        &mounts,
        &super::Proof {
            archive_dir: &archive_dir,
            dest_dir: &dest_dir,
            dest_name: &dest_name,
            file_mount: None,
        },
    )
    .expect_err("disjointness is unknown");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(
        failure.detail.contains("cannot be proved disjoint"),
        "{}",
        failure.detail
    );
    assert_eq!(
        fs::read(root.path("/work/alias/pkg.tar")).expect("archive"),
        b"x"
    );
}

#[test]
fn a_descendant_bind_hides_the_destination_from_the_path_walk() {
    in_private_mounts("archive::archive_tests::a_descendant_bind_in_a_namespace");
}

#[test]
fn a_file_mount_hides_the_archive_inside_the_destination() {
    in_private_mounts("archive::archive_tests::a_file_mount_in_a_namespace");
}

#[test]
fn a_mount_on_the_archive_file_is_overlap() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest/nested")).expect("nested");
    let (archive_dir, _, archive_path) =
        super::open_parent(&root.path("/work/pkg.tar")).expect("archive");
    let (dest_dir, dest_name, dest_path) =
        super::open_parent(&root.path("/work/dest")).expect("destination");
    let source = root.path("/work/dest/nested/pkg.tar");
    let mounts = vec![
        super::Mount {
            id: 1,
            device: "8:1".to_owned(),
            root: Path::new("/").to_path_buf(),
            point: Path::new("/").to_path_buf(),
        },
        super::Mount {
            id: 2,
            device: "8:1".to_owned(),
            root: source,
            point: archive_path.clone(),
        },
    ];
    let failure = super::prove_disjoint(
        &archive_path,
        &dest_path,
        &mounts,
        &super::Proof {
            archive_dir: &archive_dir,
            dest_dir: &dest_dir,
            dest_name: &dest_name,
            file_mount: None,
        },
    )
    .expect_err("overlap");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(failure.detail.contains("overlap"), "{}", failure.detail);
}

#[test]
fn an_unresolved_file_mount_is_not_treated_as_disjoint() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest")).expect("dest");
    let (archive_dir, _, archive_path) =
        super::open_parent(&root.path("/work/pkg.tar")).expect("archive");
    let (dest_dir, dest_name, dest_path) =
        super::open_parent(&root.path("/work/dest")).expect("destination");
    let mounts = vec![super::Mount {
        id: 2,
        device: "9:9".to_owned(),
        root: Path::new("/hidden/pkg.tar").to_path_buf(),
        point: archive_path.clone(),
    }];
    let failure = super::prove_disjoint(
        &archive_path,
        &dest_path,
        &mounts,
        &super::Proof {
            archive_dir: &archive_dir,
            dest_dir: &dest_dir,
            dest_name: &dest_name,
            file_mount: Some(&mounts[0]),
        },
    )
    .expect_err("disjointness is unknown");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(
        failure.detail.contains("cannot be proved disjoint"),
        "{}",
        failure.detail
    );
}

fn in_private_mounts(test: &str) {
    use std::fmt::Write as _;
    let binary = std::env::current_exe().expect("the test binary");
    let inner = [
        "--exact",
        test,
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ];
    let mut tried = String::new();
    for launcher in [
        &["unshare", "--user", "--map-root-user", "--mount", "--"][..],
        &[
            "sudo",
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "--",
        ][..],
    ] {
        let held = std::process::Command::new(launcher[0])
            .args(&launcher[1..])
            .arg(&binary)
            .args(inner)
            .output()
            .expect("a launcher");
        let (out, err) = (
            String::from_utf8_lossy(&held.stdout),
            String::from_utf8_lossy(&held.stderr),
        );
        if out.contains("bind mounts made") {
            assert!(
                held.status.success() && out.contains("1 passed"),
                "{launcher:?}: {out}{err}"
            );
            return;
        }
        let _ = writeln!(tried, "{launcher:?}: {out}{err}");
    }
    panic!("no launcher could make the bind mounts:\n{tried}");
}

/// The archive is reached through a bind of a directory inside the destination. The path walk
/// never sees the destination root, and the unpack is refused before it writes.
#[test]
#[ignore = "runs inside the namespace that a_descendant_bind_hides_the_destination_from_the_path_walk makes"]
fn a_descendant_bind_in_a_namespace() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest/nested")).expect("nested");
    fs::write(root.path("/work/dest/keep"), b"stay").expect("keep");
    let (bytes, digest) = release("tar");
    fs::write(root.path("/work/dest/nested/pkg.tar"), &bytes).expect("archive");
    fs::create_dir_all(root.path("/work/alias")).expect("alias");
    let mounted = std::process::Command::new("mount")
        .arg("--bind")
        .arg(root.path("/work/dest/nested"))
        .arg(root.path("/work/alias"))
        .status()
        .expect("mount");
    assert!(mounted.success(), "bind mount");
    println!("bind mounts made");
    let input = order("/work/alias/pkg.tar", &digest, "/work/dest", "tar");
    let failure = archive_unpack(&root, &input).expect_err("overlap");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(failure.detail.contains("overlap"), "{}", failure.detail);
    assert_eq!(
        fs::read(root.path("/work/dest/keep")).expect("keep"),
        b"stay"
    );
    assert_eq!(
        fs::read(root.path("/work/dest/nested/pkg.tar")).expect("archive"),
        bytes
    );
    assert_eq!(hidden(&root, "/work"), Vec::<String>::new());
    assert!(std::process::Command::new("umount")
        .arg(root.path("/work/alias"))
        .status()
        .expect("umount")
        .success());
}

#[test]
fn a_pack_digest_is_stable_and_a_mismatched_unpack_is_refused() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree/sub")).expect("tree");
    write_file(&root, "/work/tree/file", b"one\n");
    write_file(&root, "/work/tree/sub/nested", b"two\n");
    fs::set_permissions(
        root.path("/work/tree/sub"),
        fs::Permissions::from_mode(0o700),
    )
    .expect("mode");
    fs::set_permissions(
        root.path("/work/tree/sub/nested"),
        fs::Permissions::from_mode(0o640),
    )
    .expect("mode");
    std::os::unix::fs::symlink("../file", root.path("/work/tree/sub/up")).expect("symlink");
    fs::hard_link(root.path("/work/tree/file"), root.path("/work/tree/alias")).expect("hard link");

    let input = json!({"source": "/work/tree", "archive": "/work/out.tar", "format": "tar", "mode": "0600"});
    let packed = archive_pack(&root, &input).expect("pack");
    assert_eq!(packed.changes, 1);
    assert_eq!(packed.entries, 5);
    assert_eq!(mode(&root, "/work/out.tar"), 0o600);
    let archive_inode = inode(&root, "/work/out.tar");
    let again = archive_pack(&root, &input).expect("repeat");
    assert_eq!(again.changes, 0);
    assert_eq!(again.sha256, packed.sha256);
    assert_eq!(again.entries, 5);
    assert_eq!(inode(&root, "/work/out.tar"), archive_inode);

    let gz_input = json!({"source": "/work/tree", "archive": "/work/out.tar.gz", "format": "tar.gz", "mode": "0600"});
    let gz = archive_pack(&root, &gz_input).expect("gzip");
    assert_eq!(gz.changes, 1);
    assert_eq!(gz.entries, 5);
    assert_ne!(gz.sha256, packed.sha256);
    let gz_again = archive_pack(&root, &gz_input).expect("gzip repeat");
    assert_eq!(gz_again.changes, 0);
    assert_eq!(gz_again.sha256, gz.sha256);

    let unpack = order("/work/out.tar", &packed.sha256, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &unpack).expect("unpack"), 1);
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
    assert_eq!(text(&root, "/work/dest/sub/nested"), "two\n");
    assert_eq!(mode(&root, "/work/dest/sub"), 0o700);
    assert_eq!(mode(&root, "/work/dest/sub/nested"), 0o640);
    assert_eq!(
        fs::read_link(root.path("/work/dest/sub/up")).expect("link"),
        Path::new("../file")
    );
    assert_eq!(
        inode(&root, "/work/dest/alias"),
        inode(&root, "/work/dest/file")
    );
    let kept = inode(&root, "/work/dest/file");
    let refused = order(
        "/work/out.tar",
        &flipped(&packed.sha256),
        "/work/dest",
        "tar",
    );
    assert_eq!(
        code(archive_unpack(&root, &refused)),
        "archive.digest_mismatch"
    );
    assert_eq!(inode(&root, "/work/dest/file"), kept);
    assert_eq!(text(&root, "/work/dest/file"), "one\n");
}

#[test]
fn a_pack_does_not_follow_a_link_out_of_the_directory() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree")).expect("tree");
    fs::create_dir_all(root.path("/work/other")).expect("other");
    write_file(&root, "/work/tree/keep", b"yes");
    write_file(&root, "/work/other/secret", b"SECRET");
    std::os::unix::fs::symlink("../other", root.path("/work/tree/out")).expect("symlink");
    let input = json!({"source": "/work/tree", "archive": "/work/out.tar", "format": "tar", "mode": "0644"});
    let packed = archive_pack(&root, &input).expect("pack");
    assert_eq!(packed.entries, 2);
    assert_eq!(packed.changes, 1);
    let bytes = fs::read(root.path("/work/out.tar")).expect("archive");
    assert!(!bytes.windows(6).any(|window| window == b"SECRET"));
    let again = archive_pack(&root, &input).expect("repeat");
    assert_eq!(again.changes, 0);
    assert_eq!(again.sha256, packed.sha256);
}

#[test]
fn checkout_pack_excludes_the_protected_environment_and_preserves_a_linked_index() {
    let root = root();
    let common = "/work/owner/.git";
    let git = "/work/owner/.git/worktrees/move";
    let checkout = "/work/move";
    write_file(&root, &format!("{common}/HEAD"), b"ref: refs/heads/base\n");
    write_file(
        &root,
        &format!("{common}/config"),
        b"[core]\n\tbare = false\n",
    );
    write_file(&root, &format!("{common}/index.lock"), b"excluded lock");
    write_file(&root, &format!("{git}/HEAD"), b"ref: refs/heads/move\n");
    write_file(&root, &format!("{git}/index"), b"selected index");
    write_file(&root, &format!("{git}/logs/HEAD"), b"selected reflog");
    write_file(&root, &format!("{git}/commondir"), b"../..\n");
    write_file(&root, &format!("{git}/gitdir"), b"../../../../move/.git\n");
    write_file(
        &root,
        &format!("{checkout}/.git"),
        b"gitdir: ../owner/.git/worktrees/move\n",
    );
    write_file(
        &root,
        &format!("{checkout}/config/runtime.env"),
        b"exclude-this-value",
    );
    write_file(
        &root,
        &format!("{checkout}/ignored-cache"),
        b"retained ignored file",
    );
    let layout = archive_checkout_read(&root, &json!({"source": checkout, "common_dir": common}))
        .expect("observe the admitted linked checkout");
    let layout = serde_json::to_value(layout).expect("serialize checkout layout");
    assert_eq!(layout["source"], checkout);
    assert_eq!(layout["git_dir"], git);
    assert_eq!(layout["common_dir"], common);
    assert!(archive_checkout_read(&root, &json!({"source": checkout})).is_err());
    let input = json!({
        "source": checkout, "archive": "/work/out.tar", "format": "tar", "mode": "0600",
        "checkout": {"git_dir": git, "common_dir": common, "environment": "config/runtime.env",
            "identity": layout["identity"]}
    });
    let packed = archive_pack(&root, &input).expect("pack the exact checkout");
    let bytes = fs::read(root.path("/work/out.tar")).expect("archive");
    assert_eq!(
        packed.bytes,
        Some(u64::try_from(bytes.len()).expect("test archive length fits"))
    );
    assert_eq!(packed.archive.as_deref(), Some("/work/out.tar"));
    assert!(!bytes
        .windows(18)
        .any(|window| window == b"exclude-this-value"));
    let unpack = order("/work/out.tar", &packed.sha256, "/work/dest", "tar");
    archive_unpack(&root, &unpack).expect("unpack");
    assert_eq!(
        text(&root, "/work/dest/.git/HEAD"),
        "ref: refs/heads/move\n"
    );
    assert_eq!(text(&root, "/work/dest/.git/index"), "selected index");
    assert_eq!(text(&root, "/work/dest/.git/logs/HEAD"), "selected reflog");
    assert_eq!(
        text(&root, "/work/dest/ignored-cache"),
        "retained ignored file"
    );
    for path in ["config/runtime.env", ".git/index.lock", ".git/worktrees"] {
        assert!(!root.path(&format!("/work/dest/{path}")).exists());
    }
    assert_eq!(archive_pack(&root, &input).expect("repeat").changes, 0);
    fs::rename(root.path(checkout), root.path("/work/retired")).expect("retire admitted checkout");
    write_file(
        &root,
        &format!("{checkout}/.git"),
        b"gitdir: ../owner/.git/worktrees/move\n",
    );
    assert!(archive_pack(&root, &input).is_err());
}

#[test]
fn checkout_pack_refuses_shared_metadata_and_an_environment_alias_before_publication() {
    let root = root();
    write_file(&root, "/work/tree/.git/HEAD", b"ref: refs/heads/main\n");
    write_file(
        &root,
        "/work/tree/.git/worktrees/other/gitdir",
        b"another checkout\n",
    );
    let layout = archive_checkout_read(&root, &json!({"source": "/work/tree"})).expect("checkout layout");
    let layout = serde_json::to_value(layout).expect("serialize checkout layout");
    let input = json!({
        "source": "/work/tree", "archive": "/work/out.tar", "format": "tar", "mode": "0600",
        "checkout": {"git_dir": "/work/tree/.git", "common_dir": "/work/tree/.git", "environment": ".env",
            "identity": layout["identity"]}
    });
    assert_eq!(
        archive_pack(&root, &input).unwrap_err().code,
        "archive.pack_failed"
    );
    assert!(!root.path("/work/out.tar").exists());
    fs::remove_dir_all(root.path("/work/tree/.git/worktrees")).expect("remove dependent");
    write_file(&root, "/work/tree/.env", b"protected");
    fs::hard_link(root.path("/work/tree/.env"), root.path("/work/tree/shadow")).expect("alias");
    assert_eq!(
        archive_pack(&root, &input).unwrap_err().code,
        "archive.pack_failed"
    );
    assert!(!root.path("/work/out.tar").exists());
}

#[test]
fn absent_only_unpack_returns_the_installed_directory_and_refuses_a_second_install() {
    let root = root();
    write_file(&root, "/work/source/marker", b"fixture");
    let archive = "/work/source.tar";
    let destination = "/work/target";
    let pack = archive_pack(
        &root,
        &json!({
            "source": "/work/source",
            "archive": archive,
            "format": "tar",
            "mode": "0600",
        }),
    )
    .expect("pack fixture");
    let mut unpack = order(archive, &pack.sha256, destination, "tar");
    unpack["owner"] = json!({"user": "fixture", "group": "fixture", "mode": "0750"});
    let report = serde_json::to_value(archive_unpack_new(&root, &unpack).expect("install"))
        .expect("encode report");
    let metadata = fs::symlink_metadata(root.path(destination)).expect("installed directory");
    assert_eq!(report["path"], destination);
    assert_eq!(
        report["identity"],
        json!({"device": metadata.dev(), "inode": metadata.ino()})
    );
    assert_eq!(mode(&root, destination), 0o750);
    assert_eq!(text(&root, "/work/target/marker"), "fixture");
    assert_eq!(
        archive_unpack_new(&root, &unpack).unwrap_err().code,
        "archive.destination_occupied"
    );
    assert_eq!(inode(&root, destination), metadata.ino());
    assert_eq!(names(&root, "/work"), ["source", "source.tar", "target"]);
}

#[test]
fn the_published_archive_is_the_directory_that_was_checked() {
    let root = root();
    fs::create_dir_all(root.path("/work/live/tree")).expect("tree");
    write_file(&root, "/work/live/tree/keep", b"yes");
    fs::create_dir_all(root.path("/decoy/live/tree")).expect("decoy");
    write_file(&root, "/decoy/live/tree/keep", b"NO");
    let checked = inode(&root, "/work/live");
    let _guard = SwapAncestor::after_open(
        &root.path("/work"),
        &root.path("/parked"),
        &root.path("/decoy"),
    );
    let input = json!({
        "source": "/work/live/tree",
        "archive": "/work/live/out.tar",
        "format": "tar",
        "mode": "0644"
    });
    let packed = archive_pack(&root, &input).expect("pack");
    assert_eq!(packed.changes, 1);
    assert_eq!(packed.entries, 1);
    let published = root.path("/parked/live/out.tar");
    assert!(
        published.is_file(),
        "the archive is in the checked directory"
    );
    assert_eq!(inode(&root, "/parked/live"), checked);
    assert!(!root.path("/decoy/live/out.tar").exists());
    assert!(!root.path("/work/live/out.tar").exists());
    let bytes = fs::read(&published).expect("archive");
    assert_eq!(sha256(&bytes), packed.sha256);
    assert!(bytes.windows(3).any(|window| window == b"yes"));
    assert!(!bytes.windows(2).any(|window| window == b"NO"));
    assert_eq!(mode(&root, "/parked/live/out.tar"), 0o644);
}

#[test]
fn an_archive_inside_the_source_is_refused() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree/sub")).expect("sub");
    write_file(&root, "/work/tree/keep", b"yes");
    std::os::unix::fs::symlink("tree", root.path("/work/alias")).expect("alias");
    fs::create_dir_all(root.path("/work/alias/sub")).expect("alias sub");
    for archive in [
        "/work/tree/sub/out.tar",
        "/work/tree/out.tar",
        "/work/tree",
        "/work/alias/sub/out.tar",
    ] {
        let input = json!({
            "source": "/work/tree",
            "archive": archive,
            "format": "tar",
            "mode": "0644"
        });
        let failure = archive_pack(&root, &input).expect_err(archive);
        assert_eq!(
            failure.code, "host.input_invalid",
            "{archive} {}",
            failure.detail
        );
        assert!(
            failure.detail.contains("sits inside"),
            "{archive} {}",
            failure.detail
        );
    }
    assert_eq!(text(&root, "/work/tree/keep"), "yes");
    assert_eq!(hidden(&root, "/work/tree"), Vec::<String>::new());
    assert!(!root.path("/work/tree/out.tar").exists());
    assert!(!root.path("/work/tree/sub/out.tar").exists());
    assert!(!root.path("/work/alias/sub/out.tar").exists());
}

/// The archive parent is replaced after the source handle is open. The decoy is not the opened
/// parent, so the pack writes nothing there.
#[test]
fn a_directory_changed_during_acquisition_is_not_packed() {
    let root = root();
    fs::create_dir_all(root.path("/work/src")).expect("src");
    write_file(&root, "/work/src/keep", b"yes");
    fs::create_dir_all(root.path("/work/out")).expect("out");
    fs::create_dir_all(root.path("/parked")).expect("parked");
    fs::create_dir_all(root.path("/decoy/out")).expect("decoy");
    write_file(&root, "/decoy/out/marker", b"NO");
    let _guard = SwapAcquire::during(
        &root.path("/work/out"),
        &root.path("/parked/out"),
        &root.path("/decoy/out"),
    );
    let input = json!({
        "source": "/work/src",
        "archive": "/work/out/pkg.tar",
        "format": "tar",
        "mode": "0644"
    });
    let failure = archive_pack(&root, &input).expect_err("changed");
    assert_eq!(failure.code, "archive.pack_failed");
    assert!(failure.detail.contains("changed"), "{}", failure.detail);
    assert_eq!(text(&root, "/work/src/keep"), "yes");
    assert_eq!(text(&root, "/work/out/marker"), "NO");
    assert!(!root.path("/work/out/pkg.tar").exists());
    assert!(!root.path("/parked/out/pkg.tar").exists());
    assert_eq!(hidden(&root, "/work/out"), Vec::<String>::new());
    assert_eq!(hidden(&root, "/parked/out"), Vec::<String>::new());
    assert!(!root.path("/decoy/out").exists());
}

/// The file is rewritten after the first bytes are read. The old bytes are armed to return before
/// publication, so a check that waits until then would hide the rewrite. The pack refuses at the
/// read, the rewrite is what remains, and nothing is published.
#[test]
fn a_file_changed_during_the_read_is_not_packed() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree")).expect("tree");
    let path = root.path("/work/tree/file");
    let old = vec![b'A'; 32 * 1024];
    let new = vec![b'B'; old.len()];
    write_file(&root, "/work/tree/file", &old);
    let _rewrite = RewriteDuringRead::at(&path, &new);
    let _restore = ReplaceBeforePublish::at(&path, &old);
    let input = json!({
        "source": "/work/tree",
        "archive": "/work/out.tar",
        "format": "tar",
        "mode": "0644"
    });
    let failure = archive_pack(&root, &input).expect_err("changed");
    assert_eq!(failure.code, "archive.pack_failed");
    assert!(failure.detail.contains("changed"), "{}", failure.detail);
    assert_eq!(fs::read(&path).expect("file"), new);
    assert!(!root.path("/work/out.tar").exists());
    assert_eq!(hidden(&root, "/work"), Vec::<String>::new());
}

/// A later hard-link name is part of the snapshot. Replacing it after the archive is filled
/// discards the scratch file.
#[test]
fn a_hard_link_replaced_before_publish_is_not_packed() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree")).expect("tree");
    write_file(&root, "/work/tree/file", b"alpha");
    fs::hard_link(root.path("/work/tree/file"), root.path("/work/tree/link")).expect("link");
    let _guard = ReplaceBeforePublish::at(&root.path("/work/tree/link"), b"beta");
    let input = json!({
        "source": "/work/tree",
        "archive": "/work/out.tar",
        "format": "tar",
        "mode": "0644"
    });
    let failure = archive_pack(&root, &input).expect_err("drift");
    assert_eq!(failure.code, "archive.pack_failed");
    assert!(failure.detail.contains("changed"), "{}", failure.detail);
    assert_eq!(
        fs::read(root.path("/work/tree/file")).expect("file"),
        b"alpha"
    );
    assert_eq!(
        fs::read(root.path("/work/tree/link")).expect("link"),
        b"beta"
    );
    assert_ne!(
        inode(&root, "/work/tree/link"),
        inode(&root, "/work/tree/file")
    );
    assert!(!root.path("/work/out.tar").exists());
    assert_eq!(hidden(&root, "/work"), Vec::<String>::new());
}

#[test]
fn a_bound_archive_parent_is_inside_the_source() {
    use std::fmt::Write as _;
    let test = std::env::current_exe().expect("the test binary");
    let inner = [
        "--exact",
        "archive::archive_tests::a_bound_archive_parent_in_a_namespace",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ];
    let mut tried = String::new();
    for launcher in [
        &["unshare", "--user", "--map-root-user", "--mount", "--"][..],
        &[
            "sudo",
            "-n",
            "unshare",
            "--mount",
            "--propagation",
            "private",
            "--",
        ][..],
    ] {
        let held = std::process::Command::new(launcher[0])
            .args(&launcher[1..])
            .arg(&test)
            .args(inner)
            .output()
            .expect("a launcher");
        let (out, err) = (
            String::from_utf8_lossy(&held.stdout),
            String::from_utf8_lossy(&held.stderr),
        );
        if out.contains("bind mounts made") {
            assert!(
                held.status.success() && out.contains("1 passed"),
                "{launcher:?}: {out}{err}"
            );
            return;
        }
        let _ = writeln!(tried, "{launcher:?}: {out}{err}");
    }
    panic!("no launcher could make the bind mounts:\n{tried}");
}

/// The archive parent is a bind of a directory inside the source. The opened handles overlap, and
/// the pack is refused before it writes.
#[test]
#[ignore = "runs inside the namespace that a_bound_archive_parent_is_inside_the_source makes"]
fn a_bound_archive_parent_in_a_namespace() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree/nested")).expect("nested");
    write_file(&root, "/work/tree/keep", b"yes");
    fs::create_dir_all(root.path("/work/alias")).expect("alias");
    let mounted = std::process::Command::new("mount")
        .arg("--bind")
        .arg(root.path("/work/tree/nested"))
        .arg(root.path("/work/alias"))
        .status()
        .expect("mount");
    assert!(mounted.success(), "bind mount");
    println!("bind mounts made");
    let input = json!({
        "source": "/work/tree",
        "archive": "/work/alias/out.tar",
        "format": "tar",
        "mode": "0644"
    });
    let failure = archive_pack(&root, &input).expect_err("overlap");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(failure.detail.contains("sits inside"), "{}", failure.detail);
    assert_eq!(
        fs::read(root.path("/work/tree/keep")).expect("keep"),
        b"yes"
    );
    assert!(!root.path("/work/tree/nested/out.tar").exists());
    assert!(!root.path("/work/alias/out.tar").exists());
    assert_eq!(hidden(&root, "/work/tree/nested"), Vec::<String>::new());
    assert!(std::process::Command::new("umount")
        .arg(root.path("/work/alias"))
        .status()
        .expect("umount")
        .success());
}

/// The archive path is a bind mount of a file inside the destination. The mount on that file is
/// part of the check, and the source entry stays.
#[test]
#[ignore = "runs inside the namespace that a_file_mount_hides_the_archive_inside_the_destination makes"]
fn a_file_mount_in_a_namespace() {
    let root = root();
    fs::create_dir_all(root.path("/work/dest/nested")).expect("nested");
    fs::write(root.path("/work/dest/keep"), b"stay").expect("keep");
    let (bytes, digest) = release("tar");
    fs::write(root.path("/work/dest/nested/pkg.tar"), &bytes).expect("source");
    fs::write(root.path("/work/pkg.tar"), b"placeholder").expect("mount point");
    let mounted = std::process::Command::new("mount")
        .arg("--bind")
        .arg(root.path("/work/dest/nested/pkg.tar"))
        .arg(root.path("/work/pkg.tar"))
        .status()
        .expect("mount");
    assert!(mounted.success(), "bind mount");
    println!("bind mounts made");
    let input = order("/work/pkg.tar", &digest, "/work/dest", "tar");
    let failure = archive_unpack(&root, &input).expect_err("overlap");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(failure.detail.contains("overlap"), "{}", failure.detail);
    assert_eq!(
        fs::read(root.path("/work/dest/keep")).expect("keep"),
        b"stay"
    );
    assert_eq!(
        fs::read(root.path("/work/dest/nested/pkg.tar")).expect("source"),
        bytes
    );
    assert!(!root.path("/work/dest/file").exists());
    assert_eq!(hidden(&root, "/work"), Vec::<String>::new());
    assert!(std::process::Command::new("umount")
        .arg(root.path("/work/pkg.tar"))
        .status()
        .expect("umount")
        .success());
}

#[test]
fn a_changed_parent_is_not_published_into() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/pkg.tar", &bytes);
    let from = root.path("/work");
    let to = root.path("/held");
    let _guard = super::MoveParent::before_publish(&from, &to);
    let input = order("/work/pkg.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &input).expect("held parent"), 1);
    assert_eq!(fs::read(from.join("planted")).expect("planted"), b"new");
    assert!(!from.join("dest").exists());
    assert!(!from.join("pkg.tar").exists());
    assert_eq!(fs::read(to.join("pkg.tar")).expect("source"), bytes);
    assert_eq!(
        fs::read_to_string(to.join("dest/file")).expect("file"),
        "one\n"
    );
    assert_eq!(hidden(&root, "/held"), Vec::<String>::new());
}

#[test]
fn an_exchange_publishes_into_the_opened_parent() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/pkg.tar", &bytes);
    let first = order("/work/pkg.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &first).expect("create"), 1);
    let mut raw = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut raw);
        append_file(&mut builder, "file", b"two\n", 0o644);
        builder.finish().expect("finish");
    }
    let digest = sha256(&raw);
    write_file(&root, "/work/pkg.tar", &raw);
    let source = inode(&root, "/work/pkg.tar");
    let from = root.path("/work");
    let to = root.path("/held");
    let _guard = super::MoveParent::before_publish(&from, &to);
    let again = order("/work/pkg.tar", &digest, "/work/dest", "tar");
    assert_eq!(archive_unpack(&root, &again).expect("exchange"), 1);
    assert_eq!(fs::read(from.join("planted")).expect("planted"), b"new");
    assert!(!from.join("dest").exists());
    assert!(!from.join("pkg.tar").exists());
    assert_eq!(inode(&root, "/held/pkg.tar"), source);
    assert_eq!(fs::read(to.join("pkg.tar")).expect("source"), raw);
    assert_eq!(
        fs::read_to_string(to.join("dest/file")).expect("file"),
        "two\n"
    );
    assert_eq!(hidden(&root, "/held"), Vec::<String>::new());
}

/// The archive sits inside the destination once an ancestor of its opened parent is renamed there.
/// A decoy at the old path makes a pathname walk miss that destination. The unpack refuses before
/// it writes, and both the kept file and the original archive stay.
#[test]
fn a_renamed_ancestor_is_judged_on_the_opened_tree() {
    let root = root();
    fs::create_dir_all(root.path("/top/mid/holder")).expect("holder");
    fs::create_dir_all(root.path("/top/place/parent/dest")).expect("dest");
    let (bytes, digest) = release("tar");
    fs::write(root.path("/top/mid/holder/pkg.tar"), &bytes).expect("archive");
    fs::write(root.path("/top/place/parent/dest/keep"), b"stay").expect("keep");
    let from = root.path("/top/mid");
    let to = root.path("/top/place/parent/dest/mid");
    let decoy = root.path("/top/mid/holder/pkg.tar");
    let _guard = super::MoveAncestor::after_open(&from, &to, &decoy, b"decoy");
    let input = order(
        "/top/mid/holder/pkg.tar",
        &digest,
        "/top/place/parent/dest",
        "tar",
    );
    let failure = archive_unpack(&root, &input).expect_err("overlap");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(failure.detail.contains("overlap"), "{}", failure.detail);

    let dest_id = dir_id(&root.path("/top/place/parent/dest"));
    let pathname = path_ancestors(&decoy);
    assert!(
        !pathname.contains(&dest_id),
        "the pathname walk sees the opened destination"
    );
    let opened = path_ancestors(&to.join("holder/pkg.tar"));
    assert!(
        opened.contains(&dest_id),
        "the opened tree does not contain the destination"
    );
    assert_eq!(
        fs::read(root.path("/top/place/parent/dest/keep")).expect("keep"),
        b"stay"
    );
    assert_eq!(fs::read(to.join("holder/pkg.tar")).expect("archive"), bytes);
    assert_eq!(fs::read(&decoy).expect("decoy"), b"decoy");
    assert!(!root.path("/top/place/parent/dest/file").exists());
    assert_eq!(names(&root, "/top/place/parent"), vec!["dest".to_owned()]);
    assert_eq!(hidden(&root, "/top/place/parent"), Vec::<String>::new());
}

fn dir_id(path: &Path) -> (u64, u64) {
    let meta = fs::symlink_metadata(path).expect("meta");
    (meta.dev(), meta.ino())
}

/// Parents of `path`, in the order a pathname walk would stat them.
fn path_ancestors(path: &Path) -> Vec<(u64, u64)> {
    let mut ids = Vec::new();
    let mut current = path.parent().map(Path::to_path_buf);
    while let Some(dir) = current {
        if dir.as_os_str().is_empty() {
            break;
        }
        ids.push(dir_id(&dir));
        current = dir.parent().map(Path::to_path_buf);
    }
    ids
}

#[test]
fn an_over_limit_directory_is_refused_before_its_names_are_collected() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree/a")).expect("tree");
    for index in 0..10 {
        write_file(&root, &format!("/work/tree/a/f{index}"), b"x");
    }
    write_file(&root, "/work/tree/m", b"m");
    write_file(&root, "/work/tree/z", b"z");
    let _budget = super::EntryBudget::limit(4);
    let input = json!({
        "source": "/work/tree",
        "archive": "/work/out.tar",
        "format": "tar",
        "mode": "0644"
    });
    let failure = archive_pack(&root, &input).expect_err("budget");
    assert_eq!(failure.code, "archive.entry_refused");
    assert_eq!(super::names_read(), 5);
    assert!(!root.path("/work/out.tar").exists());
}

#[test]
fn a_mode_only_change_replaces_the_archive_inode() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree")).expect("tree");
    write_file(&root, "/work/tree/file", b"one\n");
    let first = json!({
        "source": "/work/tree",
        "archive": "/work/out.tar",
        "format": "tar",
        "mode": "0600"
    });
    let packed = archive_pack(&root, &first).expect("pack");
    assert_eq!(packed.changes, 1);
    let before = inode(&root, "/work/out.tar");
    let next = json!({
        "source": "/work/tree",
        "archive": "/work/out.tar",
        "format": "tar",
        "mode": "0644"
    });
    let changed = archive_pack(&root, &next).expect("mode");
    assert_eq!(changed.changes, 1);
    assert_eq!(changed.sha256, packed.sha256);
    assert_eq!(mode(&root, "/work/out.tar"), 0o644);
    let replaced = inode(&root, "/work/out.tar");
    assert_ne!(replaced, before);
    let repeat = archive_pack(&root, &next).expect("repeat");
    assert_eq!(repeat.changes, 0);
    assert_eq!(inode(&root, "/work/out.tar"), replaced);
}

#[test]
fn a_hard_link_keeps_its_mode_when_the_archive_mode_differs() {
    let root = root();
    fs::create_dir_all(root.path("/work/tree")).expect("tree");
    write_file(&root, "/work/tree/file", b"one\n");
    let input = json!({
        "source": "/work/tree",
        "archive": "/work/out.tar",
        "format": "tar",
        "mode": "0644"
    });
    archive_pack(&root, &input).expect("pack");
    fs::set_permissions(
        root.path("/work/out.tar"),
        fs::Permissions::from_mode(0o4644),
    )
    .expect("setuid");
    fs::hard_link(root.path("/work/out.tar"), root.path("/work/also.tar")).expect("link");
    let linked = inode(&root, "/work/also.tar");
    assert_eq!(full_mode(&root, "/work/also.tar"), 0o4644);
    let again = archive_pack(&root, &input).expect("replace");
    assert_eq!(again.changes, 1);
    assert_eq!(full_mode(&root, "/work/out.tar"), 0o644);
    assert_ne!(inode(&root, "/work/out.tar"), linked);
    assert_eq!(inode(&root, "/work/also.tar"), linked);
    assert_eq!(full_mode(&root, "/work/also.tar"), 0o4644);
    let repeat = archive_pack(&root, &input).expect("repeat");
    assert_eq!(repeat.changes, 0);
    assert_eq!(inode(&root, "/work/also.tar"), linked);
    assert_eq!(full_mode(&root, "/work/also.tar"), 0o4644);
}

#[test]
fn an_owned_archive_uses_only_a_protected_sibling_destination() {
    let root = root();
    fs::create_dir_all(root.path("/work")).expect("parent");
    fs::set_permissions(root.path("/work"), fs::Permissions::from_mode(0o755)).expect("mode");
    let (uid, gid) = super::installed_owner();
    if uid == 0 || gid == 0 {
        return;
    }
    let (bytes, digest) = release("tar");
    write_file(&root, "/work/release.tar", &bytes);
    let mut input = order("/work/release.tar", &digest, "/work/dest", "tar");
    input["owner"] = json!({"uid":uid,"gid":gid});
    assert_eq!(archive_unpack(&root, &input), Ok(1));
    assert_eq!(archive_unpack(&root, &input), Ok(0));
    write_file(&root, "/work/dest/file", b"changed");
    assert_eq!(archive_unpack(&root, &input).unwrap_err().code, "archive.unpack_failed");
    assert_eq!(text(&root, "/work/dest/file"), "changed");
    input["destination"] = json!("/other/dest");
    assert_eq!(archive_unpack(&root, &input).unwrap_err().code, "host.input_invalid");
}

#[test]
fn archive_member_read_checks_exact_regular_member_and_pin() {
    let root = root();
    let data = b"executable";
    let gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tar = tar::Builder::new(gzip);
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(u64::try_from(data.len()).expect("fixture length fits"));
    tar.append_data(&mut header, "release/program", data.as_slice())
        .unwrap();
    let long_member = format!("release/{}/program", "x".repeat(110));
    tar.append_data(&mut header, &long_member, data.as_slice()).unwrap();
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    write_file(&root, "/archive.tar.gz", &bytes);
    let pin = sha256(&bytes);
    let order = |member: &str, digest: &str| {
        json!({"archive": "/archive.tar.gz", "member": member, "sha256": digest})
    };
    let read = |member, digest| super::archive_member_read(&root, &order(member, digest));
    let receipt: Value = serde_json::from_str(&read("release/program", &pin).unwrap()).unwrap();
    assert_eq!(receipt, json!({"member": "release/program", "sha256": pin}));
    let receipt: Value = serde_json::from_str(&read(&long_member, &pin).unwrap()).unwrap();
    assert_eq!(receipt, json!({"member": long_member, "sha256": pin}));
    assert!(read("program", &pin).is_err());
    assert!(read("release/program", &"0".repeat(64)).is_err());
    assert_eq!(names(&root, "/"), ["archive.tar.gz"]);
}
