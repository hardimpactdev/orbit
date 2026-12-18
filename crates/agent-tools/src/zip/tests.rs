use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;

use super::*;

const LOCAL_SIGNATURE: u32 = 0x0403_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const END_SIGNATURE: u32 = 0x0605_4b50;
const LOCAL_LEN: usize = 30;
const CENTRAL_LEN: usize = 46;
const END_LEN: usize = 22;
const STORED: u16 = 0;
const DEFLATED: u16 = 8;

/// A scratch folder removed when dropped.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("orbit-zip-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// One entry for [`zip`]: its name, content, Unix mode and whether it is deflated.
struct Item<'a> {
    name: &'a str,
    body: &'a [u8],
    mode: u32,
    deflate: bool,
}

fn file<'a>(name: &'a str, body: &'a [u8]) -> Item<'a> {
    Item {
        name,
        body,
        mode: 0o100_755,
        deflate: true,
    }
}

fn crc32(body: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(body);
    crc.sum()
}

/// A classic ZIP of `items`, as Bun's release zips are written.
fn zip(items: &[Item<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for item in items {
        let data = if item.deflate {
            let mut encoder =
                flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(item.body).unwrap();
            encoder.finish().unwrap()
        } else {
            item.body.to_vec()
        };
        let method: u16 = if item.deflate { DEFLATED } else { STORED };
        let offset = u32::try_from(out.len()).unwrap();
        let fixed = |buf: &mut Vec<u8>| {
            buf.extend_from_slice(&20u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&method.to_le_bytes());
            buf.extend_from_slice(&[0; 4]);
            buf.extend_from_slice(&crc32(item.body).to_le_bytes());
            buf.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
            buf.extend_from_slice(&u32::try_from(item.body.len()).unwrap().to_le_bytes());
            buf.extend_from_slice(&u16::try_from(item.name.len()).unwrap().to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
        };
        out.extend_from_slice(&LOCAL_SIGNATURE.to_le_bytes());
        fixed(&mut out);
        out.extend_from_slice(item.name.as_bytes());
        out.extend_from_slice(&data);
        central.extend_from_slice(&CENTRAL_SIGNATURE.to_le_bytes());
        central.extend_from_slice(&0x031eu16.to_le_bytes());
        fixed(&mut central);
        central.extend_from_slice(&[0; 6]);
        central.extend_from_slice(&(item.mode << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(item.name.as_bytes());
    }
    let cd_offset = u32::try_from(out.len()).unwrap();
    out.extend_from_slice(&central);
    let count = u16::try_from(items.len()).unwrap();
    out.extend_from_slice(&END_SIGNATURE.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&u32::try_from(central.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn is_bun(name: &str) -> bool {
    name.split_once('/')
        .is_some_and(|(top, rest)| top.starts_with("bun-linux-x64") && rest == "bun")
}

/// Extracts from `bytes` (written to a scratch archive) into a new `out`, returning the result and the scratch folder.
fn run(bytes: &[u8], max: u64) -> (io::Result<String>, Scratch) {
    let dir = Scratch::new();
    let archive = dir.path().join("a.zip");
    fs::write(&archive, bytes).unwrap();
    let result = extract_one(&archive, is_bun, &dir.path().join("out"), max);
    (result, dir)
}

#[test]
fn takes_the_one_matching_file_stored_or_deflated() {
    for deflate in [true, false] {
        let bytes = zip(&[
            Item {
                mode: 0o040_755,
                ..file("bun-linux-x64-baseline/", b"")
            },
            Item {
                deflate,
                ..file("bun-linux-x64-baseline/bun", b"bun binary")
            },
            file("bun-linux-x64-baseline/LICENSE", b"text"),
        ]);
        let (result, dir) = run(&bytes, 1024);
        assert_eq!(result.unwrap(), "bun-linux-x64-baseline/bun");
        let out = dir.path().join("out");
        assert_eq!(fs::read(&out).unwrap(), b"bun binary");
        assert_eq!(
            fs::metadata(&out).unwrap().permissions().mode() & 0o7777,
            0o755
        );
    }
}

#[test]
fn refuses_malformed_escaping_duplicate_and_ambiguous_archives() {
    let refused = |bytes: Vec<u8>, max: u64, why: &str, expect: &str| {
        let (result, dir) = run(&bytes, max);
        let error = result.expect_err(why).to_string();
        assert!(error.contains(expect), "{why}: {error}");
        assert!(!dir.path().join("out").exists(), "{why} leaves no file");
    };
    let good = zip(&[file("bun-linux-x64/bun", b"bun")]);
    refused(b"PK not a zip".to_vec(), 1024, "no end record", "EOCD");
    refused(
        good[..good.len() - 4].to_vec(),
        1024,
        "truncated",
        "Unexpected end",
    );
    refused(zip(&[]), 1024, "no matching file", "no matching file");
    refused(
        zip(&[file("other/bun", b"bun")]),
        1024,
        "another folder",
        "no matching file",
    );
    refused(
        zip(&[
            file("bun-linux-x64/bun", b"a"),
            file("bun-linux-x64-baseline/bun", b"b"),
        ]),
        1024,
        "two executables",
        "more than one matching",
    );
    refused(
        zip(&[
            file("bun-linux-x64/bun", b"a"),
            file("bun-linux-x64/bun", b"a"),
        ]),
        1024,
        "a path named twice",
        "names an entry twice",
    );
    refused(
        zip(&[file("bun-linux-x64/bun", b"a"), file("../x", b"a")]),
        1024,
        "an escaping entry",
        "leaves the folder",
    );
    refused(
        zip(&[file("bun-linux-x64/bun", b"a"), file("/etc/x", b"a")]),
        1024,
        "an absolute entry",
        "leaves the folder",
    );
    refused(
        zip(&[Item {
            mode: 0o120_777,
            ..file("bun-linux-x64/bun", b"/bin/sh")
        }]),
        1024,
        "a link",
        "is a link",
    );
    refused(
        good.clone(),
        2,
        "more than the bound",
        "unpacks to more than",
    );
    // A flipped content byte no longer matches the recorded CRC-32.
    let mut corrupt = zip(&[Item {
        deflate: false,
        ..file("bun-linux-x64/bun", b"bun")
    }]);
    let at = LOCAL_LEN + "bun-linux-x64/bun".len();
    corrupt[at] ^= 0xff;
    refused(corrupt, 1024, "a corrupt file", "Invalid checksum");
    refused(
        zip(&[
            file("bun-linux-x64/bun", b"a"),
            file("bun-linux-x64//bun", b"a"),
        ]),
        1024,
        "a path named twice once normalized",
        "appears twice",
    );
    refused(
        zip(&[
            Item {
                mode: 0o040_755,
                ..file("bun-linux-x64/bun/", b"")
            },
            file("bun-linux-x64/bun", b"a"),
        ]),
        1024,
        "a folder and a file of one name",
        "appears twice",
    );
    refused(
        zip(&[file("./bun-linux-x64/bun", b"a")]),
        1024,
        "a dotted entry",
        "leaves the folder",
    );
    refused(
        zip(&[Item {
            mode: 0o100_644,
            ..file("bun-linux-x64/bun", b"a")
        }]),
        1024,
        "a file that does not run",
        "not a regular executable",
    );
    let mut prefixed = b"junk".to_vec();
    prefixed.extend_from_slice(&good);
    refused(prefixed, 1024, "data before the archive", "No CDFH");
    // The general-purpose flag's bit 0, in the local and the central header, marks the entry encrypted.
    let mut encrypted = good.clone();
    let cd = central_start(&encrypted);
    encrypted[6] |= 1;
    encrypted[cd + 8] |= 1;
    refused(encrypted, 1024, "an encrypted entry", "is encrypted");
    // A second central entry that points at the first one's local header and data.
    let mut overlapping = zip(&[
        file("bun-linux-x64/bun", b"a"),
        file("bun-linux-x64/other", b"b"),
    ]);
    let cd = central_start(&overlapping);
    let second = cd + CENTRAL_LEN + "bun-linux-x64/bun".len();
    overlapping[second + 42..second + 46].copy_from_slice(&0u32.to_le_bytes());
    refused(overlapping, 1024, "overlapping entries", "entries overlap");
}

/// Where the central directory of a fixture from [`zip`] starts, as its end record says.
fn central_start(bytes: &[u8]) -> usize {
    let end = bytes.len() - END_LEN;
    usize::try_from(u32::from_le_bytes(
        bytes[end + 16..end + 20].try_into().unwrap(),
    ))
    .unwrap()
}

#[test]
fn refuses_archives_past_the_bounds() {
    let dir = Scratch::new();
    let refused = |archive: &Path, why: &str, expect: &str| {
        let out = dir.path().join("out");
        let error = extract_one(archive, is_bun, &out, 1024)
            .expect_err(why)
            .to_string();
        assert!(error.contains(expect), "{why}: {error}");
        assert!(!out.exists(), "{why} leaves no file");
    };
    // Refused by its size alone, before it is opened: the sparse file holds no ZIP at all.
    let large = dir.path().join("large.zip");
    fs::File::create(&large)
        .unwrap()
        .set_len(MAX_ARCHIVE_BYTES + 1)
        .unwrap();
    refused(
        &large,
        "an archive over the size bound",
        "the archive is over",
    );
    let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("f/{i}")).collect();
    let items: Vec<Item<'_>> = names.iter().map(|name| file(name, b"")).collect();
    let many = dir.path().join("many.zip");
    fs::write(&many, zip(&items)).unwrap();
    refused(
        &many,
        "more entries than the bound",
        "more than 10000 entries",
    );
    // Long names make the central directory larger than its bound with few entries.
    let names: Vec<String> = (0..300)
        .map(|i| format!("f/{i}-{}", "n".repeat(64_000)))
        .collect();
    let items: Vec<Item<'_>> = names.iter().map(|name| file(name, b"")).collect();
    let central = dir.path().join("central.zip");
    fs::write(&central, zip(&items)).unwrap();
    refused(
        &central,
        "a central directory over its bound",
        "central directory is out of bounds",
    );
}

#[test]
fn never_writes_through_an_existing_path() {
    let dir = Scratch::new();
    let archive = dir.path().join("a.zip");
    fs::write(&archive, zip(&[file("bun-linux-x64/bun", b"bun")])).unwrap();
    let victim = dir.path().join("victim");
    fs::write(&victim, b"keep").unwrap();
    let out = dir.path().join("out");
    std::os::unix::fs::symlink(&victim, &out).unwrap();
    assert!(extract_one(&archive, is_bun, &out, 1024).is_err());
    assert_eq!(fs::read(&victim).unwrap(), b"keep");
}

/// Unpacks `bytes` (written to a scratch archive) under `top` into a new empty `out`.
fn run_tree(bytes: &[u8], max: u64) -> (io::Result<()>, Scratch) {
    let dir = Scratch::new();
    let archive = dir.path().join("a.zip");
    fs::write(&archive, bytes).unwrap();
    fs::create_dir(dir.path().join("out")).unwrap();
    let result = extract_tree_under(&archive, "shell-linux64", &dir.path().join("out"), max);
    (result, dir)
}

#[test]
fn unpacks_the_tree_under_its_top_folder_with_its_modes() {
    let bytes = zip(&[
        Item {
            mode: 0o040_755,
            ..file("shell-linux64/", b"")
        },
        file("shell-linux64/shell", b"elf"),
        Item {
            mode: 0o104_644,
            ..file("shell-linux64/icudtl.dat", b"data")
        },
        Item {
            deflate: false,
            ..file("shell-linux64/locales/en-US.pak", b"pak")
        },
    ]);
    let (result, dir) = run_tree(&bytes, 10);
    result.unwrap();
    let out = dir.path().join("out");
    let mode = |name: &str| fs::metadata(out.join(name)).unwrap().permissions().mode() & 0o7777;
    assert_eq!(fs::read(out.join("shell")).unwrap(), b"elf");
    assert_eq!(mode("shell"), 0o755);
    assert_eq!(fs::read(out.join("icudtl.dat")).unwrap(), b"data");
    assert_eq!(mode("icudtl.dat"), 0o644, "the setuid bit is dropped");
    assert_eq!(fs::read(out.join("locales/en-US.pak")).unwrap(), b"pak");
    assert_eq!(mode("locales"), 0o755);
}

#[test]
fn refuses_a_tree_outside_its_top_folder_a_link_or_past_the_bound() {
    let refused = |bytes: Vec<u8>, max: u64, why: &str, expect: &str| {
        let error = run_tree(&bytes, max).0.expect_err(why).to_string();
        assert!(error.contains(expect), "{why}: {error}");
    };
    let good = || file("shell-linux64/shell", b"elf");
    refused(
        zip(&[good(), file("other/shell", b"x")]),
        1024,
        "another top folder",
        "is outside shell-linux64",
    );
    refused(
        zip(&[good(), file("shell-linux64/../x", b"x")]),
        1024,
        "an escaping entry",
        "leaves the folder",
    );
    refused(
        zip(&[
            good(),
            Item {
                mode: 0o120_777,
                ..file("shell-linux64/lib.so", b"/etc/passwd")
            },
        ]),
        1024,
        "a link",
        "is a link",
    );
    refused(
        zip(&[
            good(),
            Item {
                mode: 0o010_644,
                ..file("shell-linux64/fifo", b"")
            },
        ]),
        1024,
        "a FIFO",
        "not a regular file or folder",
    );
    refused(
        zip(&[good(), file("shell-linux64", b"x")]),
        1024,
        "a file named as the top folder",
        "not a regular file or folder",
    );
    refused(
        zip(&[good(), file("shell-linux64/more", b"elf")]),
        5,
        "files past the bound in all",
        "unpacks to more than 5 bytes",
    );
}
