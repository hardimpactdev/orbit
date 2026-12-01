use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use serde_json::{json, Value};

use super::{archive_unpack, Interrupt};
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
