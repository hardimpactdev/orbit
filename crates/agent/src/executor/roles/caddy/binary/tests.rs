use std::fs;
use std::path::{Path, PathBuf};

use super::*;

/// One tar entry for a hand-made package: a path written as given (so a test can name an unsafe one), its type flag,
/// its content and, for a link, its target.
struct Entry<'a> {
    path: &'a str,
    kind: u8,
    data: &'a [u8],
    link: &'a str,
}

fn file<'a>(path: &'a str, data: &'a [u8]) -> Entry<'a> {
    Entry {
        path,
        kind: b'0',
        data,
        link: "",
    }
}

fn folder(path: &str) -> Entry<'_> {
    Entry {
        path,
        kind: b'5',
        data: b"",
        link: "",
    }
}

/// A ustar archive of `entries`, written byte by byte so it can hold what a library writer refuses.
fn tar(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        let mut header = [0u8; 512];
        header[..entry.path.len()].copy_from_slice(entry.path.as_bytes());
        let mode = if entry.kind == b'5' || entry.path.ends_with("caddy") {
            "0000755\0"
        } else {
            "0000644\0"
        };
        header[100..108].copy_from_slice(mode.as_bytes());
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", entry.data.len()).as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[156] = entry.kind;
        header[157..157 + entry.link.len()].copy_from_slice(entry.link.as_bytes());
        header[257..265].copy_from_slice(b"ustar\x0000");
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(entry.data);
        out.resize(out.len().next_multiple_of(512), 0);
    }
    out.extend_from_slice(&[0u8; 1024]);
    out
}

/// A Debian package (`ar` with `debian-binary`, `control.tar` and `data.tar`) whose file tree is `data`.
pub(in crate::executor::roles) fn deb(dir: &Path, name: &str, data: &[u8]) -> PathBuf {
    let control = tar(&[file("./control", b"Package: caddy\n")]);
    let mut out = b"!<arch>\n".to_vec();
    for (member, bytes) in [
        ("debian-binary", &b"2.0\n"[..]),
        ("control.tar", &control),
        ("data.tar", data),
    ] {
        out.extend_from_slice(
            format!(
                "{member:<16}{:<12}{:<6}{:<6}{:<8}{:<10}`\n",
                0,
                0,
                0,
                "100644",
                bytes.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(bytes);
        if bytes.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    let path = dir.join(name);
    fs::write(&path, out).unwrap();
    path
}

/// A stand-in Caddy that prints `version` as the real one does.
pub(in crate::executor::roles) fn caddy(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho 'v{version} h1:stand-in'\n").into_bytes()
}

/// The pinned package's layout around `binary`: folders, the stock unit and Caddyfile that never leave the package.
pub(in crate::executor::roles) fn package(binary: &[u8]) -> Vec<u8> {
    tar(&[
        folder("./"),
        folder("./etc/caddy/"),
        file("./etc/caddy/Caddyfile", b":80\n"),
        folder("./lib/systemd/system/"),
        file("./lib/systemd/system/caddy.service", b"[Service]\n"),
        folder("./usr/bin/"),
        file("./usr/bin/caddy", binary),
    ])
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A fresh install, a repeat, an upgrade beside the live version and a retry over an interrupted install (the
/// script's `caddy.part`, a binary without its execute bits, a stale staging folder).
#[test]
fn installs_once_beside_the_live_version_and_retries_an_interrupted_install() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let versions = dir.join("opt/orbit/caddy");
    let old = deb(dir, "old.deb", &package(&caddy("9.9.1")));
    let new = deb(dir, "new.deb", &package(&caddy("9.9.2")));
    let live = versions.join("9.9.1/caddy");

    assert_eq!(install(&old, &live, "9.9.1"), Ok(true));
    assert_eq!(fs::read(&live).unwrap(), caddy("9.9.1"));
    assert_eq!(mode(&live), 0o755);
    assert_eq!(mode(live.parent().unwrap()), 0o755);
    // Only the binary leaves the package: no stock unit, Caddyfile or staging name.
    assert_eq!(names(&versions), ["9.9.1"]);
    assert_eq!(names(live.parent().unwrap()), ["caddy"]);
    assert_eq!(install(&old, &live, "9.9.1"), Ok(false));

    let next = versions.join("9.9.2/caddy");
    assert_eq!(install(&new, &next, "9.9.2"), Ok(true));
    assert_eq!(fs::read(&next).unwrap(), caddy("9.9.2"));
    assert_eq!(
        fs::read(&live).unwrap(),
        caddy("9.9.1"),
        "the live version stays"
    );
    assert_eq!(names(&versions), ["9.9.1", "9.9.2"]);

    fs::remove_dir_all(next.parent().unwrap()).unwrap();
    fs::create_dir_all(next.parent().unwrap()).unwrap();
    fs::write(next.with_file_name("caddy.part"), b"half").unwrap();
    fs::write(&next, b"half").unwrap();
    fs::create_dir_all(versions.join(".9.9.2.stage/.unpack")).unwrap();
    assert_eq!(install(&new, &next, "9.9.2"), Ok(true));
    assert_eq!(fs::read(&next).unwrap(), caddy("9.9.2"));
    assert_eq!(mode(&next), 0o755);
    assert_eq!(names(next.parent().unwrap()), ["caddy"]);
    assert_eq!(names(&versions), ["9.9.1", "9.9.2"]);
}

/// Every unsafe, malformed or incomplete package, and a binary of another version, is refused before anything is
/// published: the live version, an interrupted folder of the new one and the versions folder stay as they were.
#[test]
fn refuses_unsafe_or_incomplete_packages_and_keeps_what_is_live() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let versions = dir.join("opt/orbit/caddy");
    let live = versions.join("9.9.1/caddy");
    install(
        &deb(dir, "old.deb", &package(&caddy("9.9.1"))),
        &live,
        "9.9.1",
    )
    .unwrap();
    let next = versions.join("9.9.2/caddy");
    fs::create_dir_all(next.parent().unwrap()).unwrap();
    fs::write(&next, b"interrupted").unwrap();

    let good = caddy("9.9.2");
    let mut cut = package(&good);
    cut.truncate(cut.len() - 1024 - 512 + 8);
    let link = |kind: u8| {
        tar(&[
            folder("./usr/bin/"),
            Entry {
                path: "./usr/bin/caddy",
                kind,
                data: b"",
                link: "/usr/bin/sh",
            },
        ])
    };
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "escape",
            tar(&[file("./../../caddy", &good), file("./usr/bin/caddy", &good)]),
            "leaves the folder",
        ),
        (
            "absolute",
            tar(&[file("/usr/bin/caddy", &good)]),
            "leaves the folder",
        ),
        ("symlink", link(b'2'), "Symlink"),
        ("hardlink", link(b'1'), "Link"),
        (
            "duplicate",
            tar(&[file("./usr/bin/caddy", &good), file("usr/bin/caddy", &good)]),
            "appears twice",
        ),
        ("cut", cut, "cut short"),
        (
            "missing",
            tar(&[file("./usr/bin/caddy-api", &good)]),
            "has no usr/bin/caddy",
        ),
        ("wrong", package(&caddy("9.9.1")), "holds \"v9.9.1"),
        ("silent", package(b"#!/bin/sh\nexit 1\n"), "does not run"),
        (
            "garbage",
            b"not a tar archive at all".repeat(40),
            "does not unpack",
        ),
    ];
    for (name, data, expected) in cases {
        let package = deb(dir, &format!("{name}.deb"), &data);
        let error = install(&package, &next, "9.9.2").unwrap_err();
        assert!(error.contains(expected), "{name}: {error}");
        assert_eq!(fs::read(&next).unwrap(), b"interrupted", "{name}");
        assert_eq!(fs::read(&live).unwrap(), caddy("9.9.1"), "{name}");
        assert_eq!(names(&versions), ["9.9.1", "9.9.2"], "{name}");
    }
    // A file that is no Debian package, or none at all, fails in dpkg-deb.
    fs::write(dir.join("plain.deb"), b"not a package").unwrap();
    for name in ["plain.deb", "absent.deb"] {
        let error = install(&dir.join(name), &next, "9.9.2").unwrap_err();
        assert!(error.contains("dpkg-deb exit status"), "{name}: {error}");
    }
    assert_eq!(names(&versions), ["9.9.1", "9.9.2"]);

    // Paths of another shape are refused before anything is touched.
    let good = deb(dir, "good.deb", &package(&caddy("9.9.2")));
    for (binary, version) in [
        (versions.join("9.9.2/other"), "9.9.2"),
        (versions.join("9.9.3/caddy"), "9.9.2"),
        (PathBuf::from("caddy/9.9.2/caddy"), "9.9.2"),
        (versions.join("../caddy"), ".."),
    ] {
        assert!(install(&good, &binary, version).is_err(), "{binary:?}");
    }
    assert_eq!(names(&versions), ["9.9.1", "9.9.2"]);
    assert_eq!(install(&good, &next, "9.9.2"), Ok(true));
}

/// A decoder stub run as `/bin/sh <stub> --fsys-tarfile <deb>`: the stub is only read, never executed, so a fork in
/// another test thread that still holds it open for writing cannot fail the run with ETXTBSY.
fn stub(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    path.to_str().unwrap().to_owned()
}

/// Whether process `pid` has ended: gone, or a zombie its new parent has yet to reap.
fn ended(pid: &str) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let state = fs::read_to_string(format!("/proc/{pid}/stat")).ok();
        let zombie = state
            .as_deref()
            .and_then(|stat| stat.rsplit(')').next())
            .is_some_and(|rest| rest.trim_start().starts_with('Z'));
        if state.is_none() || zombie {
            return true;
        }
        if std::time::Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A decoder that prints a whole tree and then fails is refused before anything is unpacked, and so is one that prints
/// past the byte bound.
#[test]
fn a_failed_or_oversized_decode_unpacks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = dir.join("tree.tar");
    fs::write(&tree, package(&caddy("9.9.2"))).unwrap();
    let out = dir.join("out");
    fs::create_dir(&out).unwrap();
    let bounds = Bounds {
        time: Duration::from_secs(60),
        bytes: 1024 * 1024,
    };

    let failing = stub(dir, "failing", "cat \"$2\"\necho broken >&2\nexit 3\n");
    let error = decode_with(&["/bin/sh", &failing], &tree, &out, bounds).unwrap_err();
    assert!(error.contains("exit status: 3: broken"), "{error}");
    assert!(names(&out).is_empty());

    let printing = stub(dir, "printing", "cat \"$2\"\n");
    decode_with(&["/bin/sh", &printing], &tree, &out, bounds).unwrap();
    assert_eq!(fs::read(out.join("usr/bin/caddy")).unwrap(), caddy("9.9.2"));
    fs::remove_dir_all(&out).unwrap();
    fs::create_dir(&out).unwrap();
    let small = Bounds {
        bytes: 1024,
        ..bounds
    };
    let error = decode_with(&["/bin/sh", &printing], &tree, &out, small).unwrap_err();
    assert!(error.contains("printed more than 1024 bytes"), "{error}");
    assert!(names(&out).is_empty());
}

/// A decoder that stalls, or exits while a child it started keeps its output open, is stopped at the time bound: its
/// whole process group is killed and reaped, the child included, and nothing is unpacked.
#[test]
fn a_hung_decoder_and_a_child_holding_its_output_are_killed_at_the_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let deb = dir.join("any.deb");
    fs::write(&deb, b"").unwrap();
    let out = dir.join("out");
    fs::create_dir(&out).unwrap();
    let bounds = Bounds {
        time: Duration::from_secs(1),
        bytes: 1024 * 1024,
    };
    for (name, rest) in [("stalled", "exec sleep 600"), ("left", "exit 0")] {
        let pid_file = dir.join(format!("{name}.pid"));
        let decoder = stub(
            dir,
            name,
            &format!(
                "printf 'partial'\nsleep 600 &\necho $! > {}\n{rest}\n",
                pid_file.display()
            ),
        );
        let started = std::time::Instant::now();
        let error = decode_with(&["/bin/sh", &decoder], &deb, &out, bounds).unwrap_err();
        let took = started.elapsed();
        assert!(
            error.contains("did not finish within 1 s"),
            "{name}: {error}"
        );
        assert!(took < Duration::from_secs(10), "{name}: took {took:?}");
        let child = fs::read_to_string(&pid_file).unwrap();
        assert!(ended(child.trim()), "{name}: child {child} still runs");
        assert!(names(&out).is_empty(), "{name}");
    }
}

/// The pinned Caddy package, taken apart as root: the binary is root's, mode 0755, runs as the pinned version, and a
/// repeat changes nothing. Opt-in: set `ORBIT_TEST_CADDY_DEB` to the verified pinned `.deb`, in a throwaway guest.
#[test]
#[ignore = "needs root and the pinned package in ORBIT_TEST_CADDY_DEB; run in a throwaway guest"]
fn the_real_pinned_package_installs_as_root() {
    let deb = PathBuf::from(std::env::var("ORBIT_TEST_CADDY_DEB").unwrap());
    let pin = super::super::pins::CADDY_VERSION;
    let scratch = tempfile::tempdir().unwrap();
    let binary = scratch.path().join(format!("caddy/{pin}/caddy"));
    assert_eq!(install(&deb, &binary, pin), Ok(true));
    let meta = fs::symlink_metadata(&binary).unwrap();
    assert!(meta.is_file());
    assert_eq!(std::os::unix::fs::MetadataExt::uid(&meta), 0);
    assert_eq!(mode(&binary), 0o755);
    assert_eq!(install(&deb, &binary, pin), Ok(false));
}
