use std::cell::RefCell;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::PathBuf;
use std::process::Command;

use super::super::tests::fixture_download;
use super::*;
use crate::executor::roles::runtime::{MBREGEX_PROBE, PHP_DEFINITION, PhpBuild};
use crate::executor::roles::{Step, pins, runner};

const MINOR: &str = "8.5";

fn write_exec(path: &Path, content: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Every entry under `dir` is writable by its owner alone and owned by whoever runs the test (root in a guest).
fn assert_sealed(dir: &Path) {
    let uid = fs::metadata(dir).unwrap().uid();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        assert_eq!(meta.uid(), uid, "{}", path.display());
        if meta.is_symlink() {
            continue;
        }
        assert_eq!(mode(&path) & 0o022, 0, "{}", path.display());
        assert_eq!(mode(&path) & 0o444, 0o444, "{}", path.display());
        if meta.is_dir() {
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
    }
}

/// A PHP that answers as the pinned build of [`MINOR`] would, reports `version`, and records each binary it ran.
struct FakePhp {
    version: String,
    ran: RefCell<Vec<String>>,
}

impl FakePhp {
    fn new(version: &str) -> Self {
        Self {
            version: version.to_owned(),
            ran: RefCell::default(),
        }
    }

    fn ran(&self) -> Vec<String> {
        std::mem::take(&mut self.ran.borrow_mut())
    }
}

impl System for FakePhp {
    fn exec(&self, _: u32, argv: &[String], _: Option<&[u8]>) -> Result<orbit_host::Exit, String> {
        let build: PhpBuild = serde_json::from_str(PHP_DEFINITION).unwrap();
        let release = &build.versions[MINOR];
        let ran = argv[0].clone();
        if !self.ran.borrow().contains(&ran) {
            self.ran.borrow_mut().push(ran);
        }
        let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
        let stdout = match args.as_slice() {
            ["-n", "-m"] => release
                .extensions
                .iter()
                .filter(|m| !build.without.contains(m) && !build.cli_extensions.contains(m))
                .map(|m| format!("{m}\n"))
                .collect(),
            ["-n", "-d", option, "-m"] => {
                let module = Path::new(option.trim_start_matches("extension="));
                assert!(module.is_file(), "{}", module.display());
                module.file_stem().unwrap().to_string_lossy().into_owned()
            }
            ["-n", "-r", code] if *code == MBREGEX_PROBE => String::new(),
            ["-n", "-r", "echo PHP_VERSION;"] => self.version.clone(),
            other => panic!("unexpected PHP run {other:?}"),
        };
        Ok(orbit_host::Exit {
            code: Some(0),
            stdout: stdout.into_bytes(),
            stderr: Vec::new(),
        })
    }

    fn change(&self, _: u32, _: &[String]) -> Result<String, String> {
        panic!("a runtime check must not change host state")
    }

    fn run_clean(&self, _: Duration, _: &[String]) -> Result<String, String> {
        panic!("unexpected runtime check command")
    }
}

fn tar_gz(archive: &Path, src: &Path) {
    let status = Command::new("tar")
        .arg("-czf")
        .arg(archive)
        .arg("-C")
        .arg(src)
        .arg(".")
        .status()
        .unwrap();
    assert!(status.success());
}

/// A static PHP build as the pinned archive lays it out, with `drop` left out.
fn php_archive(dir: &Path, name: &str, drop: Option<&str>) -> PathBuf {
    let build: PhpBuild = serde_json::from_str(PHP_DEFINITION).unwrap();
    let src = dir.join(format!("{name}.src"));
    let mut parts = vec!["bin/php".to_owned(), "bin/frankenphp".to_owned()];
    parts.extend(
        build
            .cli_extensions
            .iter()
            .map(|e| format!("modules/{e}.so")),
    );
    for part in parts.iter().filter(|p| Some(p.as_str()) != drop) {
        write_exec(&src.join(part), "#!/bin/sh\nexit 9\n");
    }
    fs::write(src.join("build.json"), "{}").unwrap();
    let archive = dir.join(name);
    tar_gz(&archive, &src);
    archive
}

#[test]
fn php_is_checked_in_its_staging_folder_published_once_and_checked_again() {
    let _serial = super::super::stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let archive = fixture_download(&php_archive(dir, "php.tar.gz", None));
    let php = FakePhp::new("8.5.13");
    // An interrupted run left a staging folder behind.
    write_exec(&root.join("php/.8.5.13.stage/bin/php"), "partial");

    assert_eq!(
        install(
            Language::Php,
            &root,
            MINOR,
            "8.5.13",
            LinuxArchitecture::X86_64,
            Some(&archive),
            &php
        ),
        Ok(true)
    );
    let release = root.join("php/8.5.13");
    assert_eq!(
        php.ran(),
        [root
            .join("php/.8.5.13.stage/bin/php")
            .to_string_lossy()
            .into_owned()],
        "checked before it is published"
    );
    assert_eq!(names(&root.join("php")), ["8.5.13"]);
    assert_eq!(names(&release), ["bin", "build.json", "modules"]);
    assert_eq!(names(&release.join("bin")), ["frankenphp", "php"]);
    assert_eq!(mode(&release.join("bin/frankenphp")), 0o755);
    assert_eq!(mode(&release.join("build.json")), 0o644);
    assert_sealed(&release);

    // A repeat checks the published build again without its archive.
    fs::remove_file(&archive.dest).unwrap();
    assert_eq!(
        install(
            Language::Php,
            &root,
            MINOR,
            "8.5.13",
            LinuxArchitecture::X86_64,
            Some(&archive),
            &php
        ),
        Ok(false)
    );
    assert_eq!(
        php.ran(),
        [release.join("bin/php").to_string_lossy().into_owned()]
    );
}

#[test]
fn php_refusals_leave_the_live_release_and_no_staging_folder() {
    let _serial = super::super::stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let good = php_archive(dir, "php.tar.gz", None);
    install(
        Language::Php,
        &root,
        MINOR,
        "8.5.13",
        LinuxArchitecture::X86_64,
        Some(&fixture_download(&good)),
        &FakePhp::new("8.5.13"),
    )
    .unwrap();
    symlink("8.5.13", root.join("php/8.5")).unwrap();
    let live = || {
        (
            names(&root.join("php")),
            fs::read_link(root.join("php/8.5")).unwrap(),
            names(&root.join("php/8.5.13/bin")),
        )
    };
    let before = live();

    let no_frankenphp = php_archive(dir, "no-frankenphp.tar.gz", Some("bin/frankenphp"));
    let no_module = php_archive(dir, "no-module.tar.gz", Some("modules/pcov.so"));
    let garbage = dir.join("garbage.tar.gz");
    fs::write(&garbage, b"not a tarball").unwrap();
    let truncated = dir.join("truncated.tar.gz");
    let bytes = fs::read(&good).unwrap();
    fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
    let linked_src = dir.join("linked.src");
    write_exec(&linked_src.join("bin/php"), "x");
    symlink("/bin/sh", linked_src.join("bin/frankenphp")).unwrap();
    let linked = dir.join("linked.tar.gz");
    tar_gz(&linked, &linked_src);
    for (archive, reports, why) in [
        (&good, "8.5.12", "another patch"),
        (&no_frankenphp, "8.5.14", "no FrankenPHP"),
        (&no_module, "8.5.14", "no CLI extension"),
        (&garbage, "8.5.14", "a malformed archive"),
        (&truncated, "8.5.14", "a truncated archive"),
        (&linked, "8.5.14", "a link"),
    ] {
        let error = install(
            Language::Php,
            &root,
            MINOR,
            "8.5.14",
            LinuxArchitecture::X86_64,
            Some(&fixture_download(archive)),
            &FakePhp::new(reports),
        )
        .expect_err(why);
        assert!(error.contains("8.5.14"), "{why}: {error}");
        assert_eq!(live(), before, "{why} leaves the live release");
    }
    assert!(
        install(
            Language::Php,
            &root,
            "7.0",
            "7.0.1",
            LinuxArchitecture::X86_64,
            Some(&fixture_download(&good)),
            &FakePhp::new("7.0.1")
        )
        .is_err(),
        "a minor without a static PHP definition"
    );
    assert!(
        install(
            Language::Php,
            &root,
            MINOR,
            "../8.5.14",
            LinuxArchitecture::X86_64,
            Some(&fixture_download(&good)),
            &FakePhp::new("8.5.14")
        )
        .is_err()
    );
    assert!(
        install(
            Language::Php,
            &root,
            MINOR,
            ".8.5.14",
            LinuxArchitecture::X86_64,
            Some(&fixture_download(&good)),
            &FakePhp::new("8.5.14")
        )
        .is_err()
    );
    fs::write(root.join("php/8.5.15"), "").unwrap();
    assert!(
        install(
            Language::Php,
            &root,
            MINOR,
            "8.5.15",
            LinuxArchitecture::X86_64,
            Some(&fixture_download(&good)),
            &FakePhp::new("8.5.15")
        )
        .is_err()
    );
    fs::remove_file(root.join("php/8.5.15")).unwrap();
    assert_eq!(live(), before);

    // A retry with a good archive upgrades beside the live release, whose link only the next step flips.
    assert_eq!(
        install(
            Language::Php,
            &root,
            MINOR,
            "8.5.14",
            LinuxArchitecture::X86_64,
            Some(&fixture_download(&good)),
            &FakePhp::new("8.5.14")
        ),
        Ok(true)
    );
    assert_eq!(names(&root.join("php")), ["8.5", "8.5.13", "8.5.14"]);
    assert_eq!(
        fs::read_link(root.join("php/8.5")).unwrap(),
        Path::new("8.5.13")
    );
    // A published build that no longer passes is refused, not replaced.
    fs::set_permissions(
        root.join("php/8.5.14/bin/frankenphp"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(
        install(
            Language::Php,
            &root,
            MINOR,
            "8.5.14",
            LinuxArchitecture::X86_64,
            Some(&fixture_download(&good)),
            &FakePhp::new("8.5.14")
        )
        .is_err()
    );
}

fn crc32(body: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in body {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A stored ZIP of `(name, content, unix mode)` entries, laid out as Bun's release zips are.
fn zip(path: &Path, entries: &[(&str, &[u8], u32)]) {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, body, unix) in entries {
        let offset = u32::try_from(out.len()).unwrap();
        let mut fixed = Vec::new();
        fixed.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        fixed.extend_from_slice(&crc32(body).to_le_bytes());
        let len = u32::try_from(body.len()).unwrap().to_le_bytes();
        fixed.extend_from_slice(&len);
        fixed.extend_from_slice(&len);
        fixed.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
        fixed.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&fixed);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(body);
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&[0x1e, 3]);
        central.extend_from_slice(&fixed);
        central.extend_from_slice(&[0; 6]);
        central.extend_from_slice(&(unix << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let count = u16::try_from(entries.len()).unwrap().to_le_bytes();
    let cd_offset = u32::try_from(out.len()).unwrap();
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&count);
    out.extend_from_slice(&count);
    out.extend_from_slice(&u32::try_from(central.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    fs::write(path, out).unwrap();
}

/// A stub `bun` that proves its version check runs with an empty scratch home that `TMPDIR` and `BUN_INSTALL` name
/// too, and with nothing else from the agent's environment, writes into that home as Bun may, and prints `version`.
fn bun_stub(version: &str) -> String {
    format!(
        "#!/bin/sh\n[ \"$1\" = --version ] || exit 6\n[ -d \"$HOME\" ] && [ -z \"$(ls -A \"$HOME\")\" ] || exit 5\n\
         [ \"$TMPDIR\" = \"$HOME\" ] && [ \"$BUN_INSTALL\" = \"$HOME\" ] && [ \"$DO_NOT_TRACK\" = 1 ] || exit 7\n\
         [ -z \"$CARGO_HOME$RUSTUP_HOME$USER\" ] || exit 8\nmkdir \"$HOME/.bun\"\necho {version}\n"
    )
}

fn bun_step(root: &Path, version: &str, arch: LinuxArchitecture, archive: &Path) -> Step {
    Step::RuntimeRelease {
        language: Language::Bun,
        root: root.to_str().unwrap().to_owned(),
        minor: "1.4".to_owned(),
        version: version.to_owned(),
        arch,
        archive: Some(fixture_download(archive)),
    }
}

/// Runs one Bun step through the role runner, as a converge does, and returns whether it changed anything.
fn run_bun(root: &Path, version: &str, archive: &Path) -> Result<bool, String> {
    let report = runner::run(&[bun_step(root, version, LinuxArchitecture::X86_64, archive)])?;
    Ok(report[0]["changed"].as_bool().unwrap())
}

#[test]
fn bun_takes_only_its_binary_links_bunx_and_proves_the_version() {
    let _serial = super::super::stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let stub = bun_stub("1.4.5");
    let good = dir.join("bun.zip");
    zip(
        &good,
        &[
            ("bun-linux-x64-baseline/", b"", 0o040_755),
            ("bun-linux-x64-baseline/bun", stub.as_bytes(), 0o100_755),
        ],
    );
    write_exec(&root.join("bun/.1.4.5.stage/bin/bun"), "partial");

    assert_eq!(run_bun(&root, "1.4.5", &good), Ok(true));
    let release = root.join("bun/1.4.5");
    assert_eq!(names(&root.join("bun")), ["1.4.5"]);
    assert_eq!(names(&release), ["bin"]);
    assert_eq!(names(&release.join("bin")), ["bun", "bunx"]);
    assert_eq!(fs::read(release.join("bin/bun")).unwrap(), stub.as_bytes());
    assert_eq!(mode(&release.join("bin/bun")), 0o755);
    assert_eq!(
        fs::read_link(release.join("bin/bunx")).unwrap(),
        Path::new("bun")
    );
    assert_sealed(&release);
    assert_eq!(
        run_bun(&root, "1.4.5", &good),
        Ok(false),
        "a repeat changes nothing"
    );

    symlink("1.4.5", root.join("bun/1.4")).unwrap();
    let live = || {
        (
            names(&root.join("bun")),
            fs::read_link(root.join("bun/1.4")).unwrap(),
            fs::read(release.join("bin/bun")).unwrap(),
        )
    };
    let before = live();
    let wrong = dir.join("wrong.zip");
    zip(
        &wrong,
        &[("bun-linux-x64/bun", bun_stub("1.3.0").as_bytes(), 0o100_755)],
    );
    let broken = dir.join("broken.zip");
    zip(
        &broken,
        &[("bun-linux-x64/bun", b"#!/bin/sh\nexit 3\n", 0o100_755)],
    );
    let two = dir.join("two.zip");
    zip(
        &two,
        &[
            ("bun-linux-x64/bun", stub.as_bytes(), 0o100_755),
            ("bun-linux-x64-baseline/bun", stub.as_bytes(), 0o100_755),
        ],
    );
    let link = dir.join("link.zip");
    zip(&link, &[("bun-linux-x64/bun", b"/bin/sh", 0o120_777)]);
    let escaping = dir.join("escaping.zip");
    zip(
        &escaping,
        &[
            ("bun-linux-x64/bun", stub.as_bytes(), 0o100_755),
            ("../bun", stub.as_bytes(), 0o100_755),
        ],
    );
    let none = dir.join("none.zip");
    zip(&none, &[("bun/bun", stub.as_bytes(), 0o100_755)]);
    let malformed = dir.join("malformed.zip");
    let bytes = fs::read(&good).unwrap();
    fs::write(&malformed, &bytes[..bytes.len() - 10]).unwrap();
    for (archive, why) in [
        (&wrong, "another version"),
        (&broken, "a binary that fails"),
        (&two, "two binaries"),
        (&link, "a link"),
        (&escaping, "an escaping entry"),
        (&none, "no release folder"),
        (&malformed, "a truncated zip"),
    ] {
        let error = run_bun(&root, "1.4.6", archive).expect_err(why);
        assert!(error.contains("1.4.6"), "{why}: {error}");
        assert_eq!(live(), before, "{why} leaves the live release");
    }
    // A retry with a good release upgrades beside the live one.
    let next = dir.join("next.zip");
    zip(
        &next,
        &[("bun-linux-x64/bun", bun_stub("1.4.6").as_bytes(), 0o100_755)],
    );
    assert_eq!(run_bun(&root, "1.4.6", &next), Ok(true));
    assert_eq!(names(&root.join("bun")), ["1.4", "1.4.5", "1.4.6"]);
    assert_eq!(
        fs::read_link(root.join("bun/1.4")).unwrap(),
        Path::new("1.4.5")
    );
}

#[test]
fn bun_arm64_unpacks_aarch64_zip_and_rejects_x64_zip() {
    let _serial = super::super::stub_runs();
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let root = dir.join("opt/orbit-runtime");
    let stub = bun_stub("1.4.5");
    let arm64 = dir.join("bun-arm64.zip");
    zip(
        &arm64,
        &[
            ("bun-linux-aarch64/", b"", 0o040_755),
            ("bun-linux-aarch64/bun", stub.as_bytes(), 0o100_755),
        ],
    );
    let report =
        runner::run(&[bun_step(&root, "1.4.5", LinuxArchitecture::Aarch64, &arm64)]).unwrap();
    assert_eq!(report[0]["changed"].as_bool(), Some(true));

    let x64 = dir.join("bun-x64.zip");
    zip(
        &x64,
        &[("bun-linux-x64/bun", bun_stub("1.4.6").as_bytes(), 0o100_755)],
    );
    let err =
        runner::run(&[bun_step(&root, "1.4.6", LinuxArchitecture::Aarch64, &x64)]).unwrap_err();
    assert!(err.contains("1.4.6"), "{err}");
    assert!(!root.join("bun/1.4.6").exists());
}

#[test]
fn missing_arch_pin_fails_cleanly_without_creating_directories() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("opt/orbit-runtime");
    let err = install(
        Language::Php,
        &root,
        MINOR,
        "8.5.13",
        LinuxArchitecture::Aarch64,
        None,
        &FakePhp::new("8.5.13"),
    )
    .unwrap_err();
    assert!(err.contains("linux-aarch64"), "{err}");
    assert!(!root.exists());
}

fn sha256(path: &Path) -> String {
    use sha2::{Digest as _, Sha256};
    crate::executor::roles::check::hex(&Sha256::digest(fs::read(path).unwrap()))
}

/// Runs `program` with `args` and a bare environment, as a container's `PATH` would, and returns its first line.
fn first_line(program: &Path, args: &[&str]) -> String {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", program.display());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// The pinned default PHP and Bun archives, installed as root through the runner in a scratch runtime root with the
/// minor links the plan flips after them: every step changes once and the published builds are complete, root's and
/// sealed; a repeat changes nothing; an interrupted run's staging folder and a lost release are recovered by the next
/// run alone. Opt-in: set `ORBIT_TEST_RUNTIME_ARCHIVES` to a folder holding the pinned archives named by their SHA-256
/// (the runtime parts cache), in a throwaway guest.
#[test]
#[ignore = "needs root and the pinned archives in ORBIT_TEST_RUNTIME_ARCHIVES; run in a throwaway guest"]
fn real_pinned_php_and_bun_install_as_root_through_the_runner() {
    let archives = std::env::var("ORBIT_TEST_RUNTIME_ARCHIVES")
        .expect("ORBIT_TEST_RUNTIME_ARCHIVES names the runtime parts cache");
    // SAFETY: `geteuid` returns this process's effective user id and cannot fail.
    assert_eq!(
        unsafe { libc::geteuid() },
        0,
        "the real install runs as root"
    );
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().join("opt/orbit-runtime");
    let r = root.to_str().unwrap();
    let php = pins::php(pins::PHP_DEFAULT).unwrap();
    let bun = pins::bun(pins::BUN_DEFAULT).unwrap();
    let mut steps = Vec::new();
    for (language, pin) in [(Language::Php, php), (Language::Bun, bun)] {
        let archive = Path::new(&archives).join(pin.artifact.sha256);
        assert_eq!(
            sha256(&archive),
            pin.artifact.sha256,
            "{}",
            archive.display()
        );
        steps.extend([
            Step::RuntimeRelease {
                language,
                root: r.to_owned(),
                minor: pin.minor.to_owned(),
                version: pin.version.to_owned(),
                arch: LinuxArchitecture::X86_64,
                archive: Some(fixture_download(&archive)),
            },
            Step::Link {
                path: format!("{r}/{}/{}", language.folder(), pin.minor),
                target: pin.version.to_owned(),
            },
        ]);
    }
    let changed = |steps: &[Step]| -> Vec<bool> {
        runner::run(steps)
            .unwrap()
            .iter()
            .map(|s| s["changed"].as_bool().unwrap())
            .collect()
    };

    let started = std::time::Instant::now();
    assert_eq!(
        changed(&steps),
        [true; 4],
        "a fresh root changes every step"
    );
    eprintln!("fresh install: {:?}", started.elapsed());
    let php_dir = root.join("php").join(php.version);
    let bun_dir = root.join("bun").join(bun.version);
    for release in [&php_dir, &bun_dir] {
        assert_sealed(release);
        assert_eq!(fs::metadata(release).unwrap().uid(), 0);
    }
    assert_eq!(names(&root.join("php")), [php.minor, php.version]);
    assert_eq!(names(&root.join("bun")), [bun.minor, bun.version]);
    assert_eq!(names(&php_dir.join("bin")), ["frankenphp", "php"]);
    assert_eq!(names(&bun_dir), ["bin"]);
    assert_eq!(names(&bun_dir.join("bin")), ["bun", "bunx"]);
    assert_eq!(
        fs::read_link(bun_dir.join("bin/bunx")).unwrap(),
        Path::new("bun")
    );
    let minor_bin = |folder: &str, minor: &str, name: &str| {
        root.join(folder).join(minor).join("bin").join(name)
    };
    let php_bin = minor_bin("php", php.minor, "php");
    assert_eq!(
        first_line(&php_bin, &["-n", "-r", "echo PHP_VERSION;"]),
        php.version
    );
    assert!(
        first_line(&minor_bin("php", php.minor, "frankenphp"), &["version"])
            .starts_with("FrankenPHP")
    );
    assert_eq!(
        first_line(&minor_bin("bun", bun.minor, "bun"), &["--version"]),
        bun.version
    );
    assert_eq!(
        first_line(&minor_bin("bun", bun.minor, "bunx"), &["--version"]),
        bun.version
    );
    let bun_digest = sha256(&bun_dir.join("bin/bun"));
    eprintln!("bun binary sha256 {bun_digest}");

    let started = std::time::Instant::now();
    assert_eq!(changed(&steps), [false; 4], "a repeat changes nothing");
    eprintln!("repeat: {:?}", started.elapsed());

    // An interrupted run left half a staging folder and no Bun release: the next run alone recovers it.
    fs::remove_dir_all(&bun_dir).unwrap();
    write_exec(
        &root.join(format!("bun/.{}.stage/bin/bun", bun.version)),
        "partial",
    );
    let started = std::time::Instant::now();
    assert_eq!(changed(&steps), [false, false, true, false]);
    eprintln!("recovery: {:?}", started.elapsed());
    assert_eq!(sha256(&bun_dir.join("bin/bun")), bun_digest);
    assert_eq!(names(&root.join("bun")), [bun.minor, bun.version]);
}
