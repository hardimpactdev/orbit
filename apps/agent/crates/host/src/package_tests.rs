//! `package.ensure` against a fake package manager, and against the real apt resolver in a disposable package root.
//! The fake stands in for `dpkg-query`, `apt-cache`, `apt-get` and `dpkg` on the clean command path, so those tests
//! never read the system apt database. The real-resolver tests point apt at their own root.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::json;

use super::*;

/// One installed package in the fake's database.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Record {
    version: String,
    held: bool,
}

/// The package manager the primitive talks to. `wget` starts installed so a test can see that another package stays.
struct Manager {
    root: tempfile::TempDir,
    packages: RefCell<BTreeMap<String, Record>>,
    available: RefCell<BTreeMap<String, Vec<String>>>,
    calls: RefCell<Vec<Vec<String>>>,
    /// The version `apt-get install` leaves in place of the pin.
    install_as: RefCell<Option<String>>,
    /// The next `dpkg-query` answer, once, instead of the database.
    once: RefCell<Option<String>>,
    /// The simulated transaction, once, instead of one `Inst` line for the pin.
    plan: RefCell<Option<String>>,
}

impl Manager {
    fn new() -> Self {
        let manager = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            packages: RefCell::default(),
            available: RefCell::default(),
            calls: RefCell::default(),
            install_as: RefCell::default(),
            once: RefCell::default(),
            plan: RefCell::default(),
        };
        manager.at("wget", "1.21-1");
        manager
    }

    fn at(&self, package: &str, version: &str) {
        self.packages.borrow_mut().insert(
            package.to_owned(),
            Record {
                version: version.to_owned(),
                held: false,
            },
        );
    }

    fn hold(&self, package: &str, version: &str) {
        self.packages.borrow_mut().insert(
            package.to_owned(),
            Record {
                version: version.to_owned(),
                held: true,
            },
        );
    }

    fn offer(&self, package: &str, versions: &[&str]) {
        self.available.borrow_mut().insert(
            package.to_owned(),
            versions.iter().copied().map(str::to_owned).collect(),
        );
    }

    fn leave(&self, version: &str) {
        *self.install_as.borrow_mut() = Some(version.to_owned());
    }

    fn once(&self, stdout: &str) {
        *self.once.borrow_mut() = Some(stdout.to_owned());
    }

    /// The next simulation answers `stdout` instead of one `Inst` line for the pin.
    fn transaction(&self, stdout: &str) {
        *self.plan.borrow_mut() = Some(stdout.to_owned());
    }

    /// The package database the fake holds, which is the state the commands left.
    fn database(&self) -> BTreeMap<String, Record> {
        self.packages.borrow().clone()
    }

    fn programs(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .map(|argv| {
                argv.iter()
                    .find(|arg| arg.starts_with("/usr/bin/") && *arg != "/usr/bin/env")
                    .expect("a program")
                    .clone()
            })
            .collect()
    }
}

fn operand<'a>(argv: &'a [String], prefix: &[&str]) -> Result<&'a str, String> {
    let Some(last) = argv.last() else {
        return Err("empty argv".to_owned());
    };
    if argv.len() == prefix.len() + 1
        && prefix
            .iter()
            .zip(argv.iter())
            .all(|(want, got)| want == got)
    {
        Ok(last.as_str())
    } else {
        Err(format!("unexpected argv: {argv:?}"))
    }
}

impl Manager {
    fn query(&self, package: &str) -> Result<String, String> {
        if let Some(stdout) = self.once.borrow_mut().take() {
            return Ok(stdout);
        }
        match self.packages.borrow().get(package) {
            Some(record) => {
                let status = if record.held {
                    "hold ok installed"
                } else {
                    "install ok installed"
                };
                Ok(format!("{package}\t{status}\t{}\n", record.version))
            }
            None => Err(format!("dpkg-query: no packages found matching {package}")),
        }
    }

    fn madison(&self, package: &str) -> String {
        use std::fmt::Write as _;
        let available = self.available.borrow();
        let Some(versions) = available.get(package) else {
            return String::new();
        };
        let mut lines = String::new();
        for version in versions {
            let _ = writeln!(
                lines,
                "{package} | {version} | http://example.invalid stable/main amd64 Packages"
            );
        }
        lines
    }
}

const QUERY_PREFIX: &[&str] = &[
    "/usr/bin/env",
    "LC_ALL=C",
    "/usr/bin/dpkg-query",
    "--show",
    "--showformat=${Package}\t${Status}\t${Version}\n",
    "--",
];
const MADISON_PREFIX: &[&str] = &[
    "/usr/bin/env",
    "LC_ALL=C",
    "/usr/bin/apt-cache",
    "madison",
    "--",
];
const INSTALL_PREFIX: &[&str] = &[
    "/usr/bin/env",
    "LC_ALL=C",
    "DEBIAN_FRONTEND=noninteractive",
    "/usr/bin/apt-get",
    "-o",
    "DPkg::Lock::Timeout=300",
    "-o",
    "Dpkg::Options::=--force-confdef",
    "-o",
    "Dpkg::Options::=--force-confold",
    "install",
    "--yes",
    "--no-install-recommends",
    "--no-remove",
    "--allow-downgrades",
    "--",
];
const SIMULATE_PREFIX: &[&str] = &[
    "/usr/bin/env",
    "LC_ALL=C",
    "DEBIAN_FRONTEND=noninteractive",
    "/usr/bin/apt-get",
    "-o",
    "DPkg::Lock::Timeout=300",
    "-o",
    "Dpkg::Options::=--force-confdef",
    "-o",
    "Dpkg::Options::=--force-confold",
    "--simulate",
    "install",
    "--yes",
    "--no-install-recommends",
    "--no-remove",
    "--allow-downgrades",
    "--",
];
const REMOVE_PREFIX: &[&str] = &[
    "/usr/bin/env",
    "LC_ALL=C",
    "DEBIAN_FRONTEND=noninteractive",
    "/usr/bin/dpkg",
    "--remove",
    "--",
];

impl System for Manager {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!(
            "package.ensure reads through the clean environment: {argv:?}"
        ))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("package.ensure does not use status: {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        if let Ok(package) = operand(argv, QUERY_PREFIX) {
            return self.query(package);
        }
        if let Ok(package) = operand(argv, MADISON_PREFIX) {
            return Ok(self.madison(package));
        }
        if let Ok(pin) = operand(argv, SIMULATE_PREFIX) {
            if let Some(stdout) = self.plan.borrow_mut().take() {
                return Ok(stdout);
            }
            let (package, version) = pin.split_once('=').ok_or_else(|| format!("pin: {pin}"))?;
            return Ok(format!("Inst {package} ({version} example [all])\n"));
        }
        Err(format!("unexpected read: {argv:?}"))
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        if let Ok(pin) = operand(argv, INSTALL_PREFIX) {
            let (package, version) = pin.split_once('=').ok_or_else(|| format!("pin: {pin}"))?;
            let version = self
                .install_as
                .borrow()
                .clone()
                .unwrap_or_else(|| version.to_owned());
            self.at(package, &version);
            return Ok(String::new());
        }
        if let Ok(package) = operand(argv, REMOVE_PREFIX) {
            self.packages.borrow_mut().remove(package);
            return Ok(String::new());
        }
        Err(format!("unexpected change: {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }
}

fn present(package: &str, version: &str) -> serde_json::Value {
    json!({"package": package, "state": "present", "version": version})
}

fn absent(package: &str) -> serde_json::Value {
    json!({"package": package, "state": "absent"})
}

fn at_version(version: &str) -> Record {
    Record {
        version: version.to_owned(),
        held: false,
    }
}

fn held_version(version: &str) -> Record {
    Record {
        version: version.to_owned(),
        held: true,
    }
}

fn kept() -> Record {
    at_version("1.21-1")
}

#[test]
fn verify_only_refuses_package_drift_without_invoking_a_mutation() {
    let manager = Manager::new();
    manager
        .packages
        .borrow_mut()
        .insert("hello".into(), at_version("1.0"));
    let input = |version| json!({"package": "hello", "state": "present", "version": version, "verify_only": true});
    assert_eq!(
        package_ensure(&manager, &input("1.0")).expect("same coordinate"),
        0
    );
    assert_eq!(
        package_ensure(&manager, &input("2.0"))
            .expect_err("changed coordinate")
            .code,
        "package.version_mismatch"
    );
    assert_eq!(manager.programs(), ["/usr/bin/dpkg-query"; 2]);
}

#[test]
fn first_install_sets_the_pin_and_a_repeat_changes_nothing() {
    let manager = Manager::new();
    manager.offer("hello", &["2:1.2.3-1"]);
    assert_eq!(
        package_ensure(&manager, &present("hello", "2:1.2.3-1")).expect("install"),
        1
    );
    assert_eq!(
        package_ensure(&manager, &present("hello", "2:1.2.3-1")).expect("replay"),
        0,
        "a repeat is zero changes"
    );
    assert_eq!(
        manager.programs(),
        [
            "/usr/bin/dpkg-query",
            "/usr/bin/apt-cache",
            "/usr/bin/apt-get",
            "/usr/bin/apt-get",
            "/usr/bin/dpkg-query",
            "/usr/bin/dpkg-query"
        ]
        .map(str::to_owned),
        "the replay reads and does not install again"
    );
    let apt: Vec<Vec<String>> = manager
        .calls
        .borrow()
        .iter()
        .filter(|argv| argv.iter().any(|arg| arg == "/usr/bin/apt-get"))
        .cloned()
        .collect();
    assert_eq!(
        apt[1],
        strings(&[
            "/usr/bin/env",
            "LC_ALL=C",
            "DEBIAN_FRONTEND=noninteractive",
            "/usr/bin/apt-get",
            "-o",
            "DPkg::Lock::Timeout=300",
            "-o",
            "Dpkg::Options::=--force-confdef",
            "-o",
            "Dpkg::Options::=--force-confold",
            "install",
            "--yes",
            "--no-install-recommends",
            "--no-remove",
            "--allow-downgrades",
            "--",
            "hello=2:1.2.3-1"
        ])
    );
    let mut simulated = apt[1].clone();
    let install_at = simulated
        .iter()
        .position(|arg| arg == "install")
        .expect("install");
    simulated.insert(install_at, "--simulate".to_owned());
    assert_eq!(
        apt[0], simulated,
        "simulation uses the install argument list"
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), at_version("2:1.2.3-1")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn an_upgrade_of_only_the_requested_package_is_installed() {
    let manager = Manager::new();
    manager.at("hello", "1.0");
    manager.offer("hello", &["2.0"]);
    manager.transaction("Inst hello [1.0] (2.0 example [all])\n");
    assert_eq!(
        package_ensure(&manager, &present("hello", "2.0")).expect("upgrade"),
        1
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), at_version("2.0")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn an_extra_install_in_the_transaction_is_refused_before_apt_changes_the_host() {
    let manager = Manager::new();
    manager.offer("hello", &["2.0"]);
    manager.transaction("Inst hello (2.0 example [all])\nInst extra:amd64 (1.0 example [amd64])\n");
    let error = package_ensure(&manager, &present("hello", "2.0")).expect_err("extra install");
    assert_eq!(error.code, "package.transaction");
    assert_eq!(error.detail, "hello=2.0 would install extra");
    assert!(
        manager.calls.borrow().iter().all(|argv| {
            !argv.iter().any(|arg| arg == "/usr/bin/apt-get")
                || argv.iter().any(|arg| arg == "--simulate")
        }),
        "the install does not run"
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([("wget".to_owned(), kept())]),
        "package database the fake observed"
    );
}

#[test]
fn a_repeat_of_an_installed_pin_runs_no_install() {
    let manager = Manager::new();
    manager.at("hello", "2.10-3");
    assert_eq!(
        package_ensure(&manager, &present("hello", "2.10-3")).expect("replay"),
        0
    );
    assert_eq!(manager.programs(), vec!["/usr/bin/dpkg-query".to_owned()]);
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), at_version("2.10-3")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn a_read_back_other_than_the_pin_fails_and_removes_nothing() {
    let manager = Manager::new();
    manager.offer("hello", &["2.10-3"]);
    manager.leave("1.0-1");
    let error = package_ensure(&manager, &present("hello", "2.10-3")).expect_err("mismatch");
    assert_eq!(error.code, "package.version_mismatch");
    assert!(
        manager
            .calls
            .borrow()
            .iter()
            .all(|argv| !argv.iter().any(|arg| arg == "/usr/bin/dpkg")),
        "a mismatch runs no dpkg --remove"
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), at_version("1.0-1")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn an_unavailable_pin_leaves_the_installed_package() {
    let manager = Manager::new();
    manager.at("hello", "1.0-1");
    manager.offer("hello", &["1.0-1"]);
    let error = package_ensure(&manager, &present("hello", "2.10-3")).expect_err("unavailable");
    assert_eq!(error.code, "package.unavailable");
    assert_eq!(
        manager.programs(),
        ["/usr/bin/dpkg-query", "/usr/bin/apt-cache"].map(str::to_owned)
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), at_version("1.0-1")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn removal_removes_only_that_package_and_a_repeat_changes_nothing() {
    let manager = Manager::new();
    manager.at("hello", "2.10-3");
    assert_eq!(
        package_ensure(&manager, &absent("hello")).expect("remove"),
        1
    );
    assert_eq!(
        package_ensure(&manager, &absent("hello")).expect("repeat removal"),
        0
    );
    let removal = manager
        .calls
        .borrow()
        .iter()
        .find(|argv| argv.iter().any(|arg| arg == "/usr/bin/dpkg"))
        .expect("dpkg")
        .clone();
    assert_eq!(
        removal,
        strings(&[
            "/usr/bin/env",
            "LC_ALL=C",
            "DEBIAN_FRONTEND=noninteractive",
            "/usr/bin/dpkg",
            "--remove",
            "--",
            "hello"
        ])
    );
    assert_eq!(
        manager
            .programs()
            .iter()
            .filter(|program| *program == "/usr/bin/dpkg")
            .count(),
        1,
        "the repeat runs no second removal"
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([("wget".to_owned(), kept())]),
        "package database the fake observed"
    );
}

#[test]
fn repeat_removal_of_an_absent_package_changes_nothing() {
    let manager = Manager::new();
    assert_eq!(
        package_ensure(&manager, &absent("hello")).expect("absent"),
        0
    );
    assert_eq!(manager.programs(), vec!["/usr/bin/dpkg-query".to_owned()]);
    assert_eq!(
        manager.database(),
        BTreeMap::from([("wget".to_owned(), kept())]),
        "package database the fake observed"
    );
}

#[test]
fn configuration_files_left_behind_count_as_absent() {
    let manager = Manager::new();
    manager.once("hello\tdeinstall ok config-files\t2.10-3\n");
    assert_eq!(
        package_ensure(&manager, &absent("hello")).expect("config files"),
        0
    );
    assert!(
        manager
            .calls
            .borrow()
            .iter()
            .all(|argv| !argv.iter().any(|arg| arg == "/usr/bin/dpkg")),
        "config files are not a removal"
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([("wget".to_owned(), kept())]),
        "package database the fake observed"
    );
}

#[test]
fn a_held_package_at_the_pin_changes_nothing() {
    let manager = Manager::new();
    manager.hold("hello", "2.10-3");
    manager.offer("hello", &["2.10-3"]);
    assert_eq!(
        package_ensure(&manager, &present("hello", "2.10-3")).expect("held pin"),
        0
    );
    assert_eq!(manager.programs(), vec!["/usr/bin/dpkg-query".to_owned()]);
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), held_version("2.10-3")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn a_held_package_at_another_version_fails_before_apt() {
    let manager = Manager::new();
    manager.hold("hello", "1.0-1");
    manager.offer("hello", &["2.10-3"]);
    let error = package_ensure(&manager, &present("hello", "2.10-3")).expect_err("held");
    assert_eq!(error.code, "package.held");
    assert_eq!(manager.programs(), vec!["/usr/bin/dpkg-query".to_owned()]);
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), held_version("1.0-1")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn removal_of_a_held_package_fails_before_dpkg() {
    let manager = Manager::new();
    manager.hold("hello", "2.10-3");
    let error = package_ensure(&manager, &absent("hello")).expect_err("held");
    assert_eq!(error.code, "package.held");
    assert!(manager
        .calls
        .borrow()
        .iter()
        .all(|argv| !argv.iter().any(|arg| arg == "/usr/bin/dpkg")));
    assert_eq!(
        manager.database(),
        BTreeMap::from([
            ("hello".to_owned(), held_version("2.10-3")),
            ("wget".to_owned(), kept())
        ]),
        "package database the fake observed"
    );
}

#[test]
fn an_order_cannot_name_a_command_or_an_argument_list() {
    let manager = Manager::new();
    for input in [
        json!({"package": "hello", "state": "present", "version": "2.10-3", "command": "apt-get"}),
        json!({"package": "hello", "state": "absent", "argv": ["dpkg", "--purge", "hello"]}),
        json!(["hello", "absent"]),
        json!({"package": "-hello", "state": "absent"}),
        json!({"package": "hello", "state": "present", "version": "-1"}),
        json!({"package": "hello", "state": "absent", "version": "2.10-3"}),
    ] {
        assert_eq!(
            package_ensure(&manager, &input).expect_err("refused").code,
            "host.input_invalid"
        );
    }
    assert!(
        manager.calls.borrow().is_empty(),
        "a refused order runs nothing"
    );
    assert_eq!(
        manager.database(),
        BTreeMap::from([("wget".to_owned(), kept())]),
        "package database the fake observed"
    );
}

#[test]
fn disagreeing_installed_versions_fail_before_a_change() {
    let manager = Manager::new();
    manager.once("hello\tinstall ok installed\t1.0-1\nhello\tinstall ok installed\t2.0-1\n");
    manager.offer("hello", &["2.0-1"]);
    let error = package_ensure(&manager, &present("hello", "2.0-1")).expect_err("two versions");
    assert_eq!(error.code, "package.ensure_failed");
    assert_eq!(manager.programs(), vec!["/usr/bin/dpkg-query".to_owned()]);
    assert_eq!(
        manager.database(),
        BTreeMap::from([("wget".to_owned(), kept())]),
        "package database the fake observed"
    );
}

/// A disposable apt root. `APT_CONFIG` and `dpkg --admindir` keep the real resolver off the host database.
struct Archive {
    dir: tempfile::TempDir,
    config: PathBuf,
    admindir: PathBuf,
    calls: RefCell<Vec<Vec<String>>>,
}

struct Deb {
    package: &'static str,
    version: &'static str,
    depends: Option<&'static str>,
}

impl Archive {
    fn new(installed: &[(&str, &str)], debs: &[Deb]) -> Self {
        use std::fmt::Write as _;
        let dir = tempfile::tempdir().expect("a disposable root");
        let apt = dir.path().join("apt");
        let repo = dir.path().join("repo");
        for path in [
            "etc/apt/apt.conf.d",
            "etc/apt/preferences.d",
            "etc/apt/sources.list.d",
            "var/lib/apt/lists/partial",
            "var/lib/dpkg/info",
            "var/lib/dpkg/updates",
            "var/cache/apt/archives/partial",
            "var/log/apt",
            "var/tmp",
            "tmp",
        ] {
            std::fs::create_dir_all(apt.join(path)).expect("root directory");
        }
        std::fs::create_dir_all(&repo).expect("repository");
        let mut status = String::new();
        for (package, version) in installed {
            write!(
                status,
                "Package: {package}\nStatus: install ok installed\nPriority: optional\nSection: misc\nInstalled-Size: 0\nMaintainer: Orbit <orbit@example.invalid>\nArchitecture: all\nVersion: {version}\nDescription: {package}\n\n"
            )
            .expect("status");
        }
        let admindir = apt.join("var/lib/dpkg");
        std::fs::write(admindir.join("status"), status).expect("status");
        std::fs::write(admindir.join("available"), "").expect("available");
        for deb in debs {
            build_deb(&repo, deb);
        }
        let scanned = Command::new("dpkg-scanpackages")
            .current_dir(&repo)
            .args([".", "/dev/null"])
            .output()
            .expect("dpkg-scanpackages");
        assert!(
            scanned.status.success(),
            "dpkg-scanpackages: {}",
            String::from_utf8_lossy(&scanned.stderr)
        );
        std::fs::write(repo.join("Packages"), &scanned.stdout).expect("Packages");
        let repo_list = repo.display();
        std::fs::write(
            apt.join("etc/apt/sources.list"),
            format!("deb [trusted=yes] file:{repo_list} ./\n"),
        )
        .expect("sources.list");
        let config = dir.path().join("apt.conf");
        let apt_dir = apt.display();
        let admin = admindir.display();
        let log = apt.join("var/log/dpkg.log");
        std::fs::write(
            &config,
            format!(
                "Dir \"{apt_dir}\";\nDir::State::status \"{admin}/status\";\nDPkg::Options:: \"--admindir={admin}\";\nDPkg::Options:: \"--force-not-root\";\nDPkg::Options:: \"--force-script-chrootless\";\nDPkg::Options:: \"--log={log}\";\nDebug::NoLocking \"true\";\nAPT::Sandbox::User \"root\";\n",
                log = log.display()
            ),
        )
        .expect("apt.conf");
        let archive = Self {
            dir,
            config,
            admindir,
            calls: RefCell::default(),
        };
        let updated = Command::new("apt-get")
            .env("APT_CONFIG", &archive.config)
            .env("DEBIAN_FRONTEND", "noninteractive")
            .arg("update")
            .output()
            .expect("apt-get update");
        assert!(
            updated.status.success(),
            "apt-get update: {}",
            String::from_utf8_lossy(&updated.stderr)
        );
        archive
    }

    fn installed(&self) -> String {
        std::fs::read_to_string(self.admindir.join("status")).expect("status")
    }

    fn isolated(&self, argv: &[String]) -> Vec<String> {
        let mut isolated = Vec::with_capacity(argv.len() + 1);
        for arg in argv {
            if let Some(source) = arg.strip_prefix("Dir::Etc::sourcelist=") {
                isolated.push(format!(
                    "Dir::Etc::sourcelist={}",
                    self.path(source).display()
                ));
            } else {
                isolated.push(arg.clone());
            }
            if arg == "/usr/bin/dpkg" || arg == "/usr/bin/dpkg-query" {
                isolated.push(format!("--admindir={}", self.admindir.display()));
            }
            if arg == "/usr/bin/dpkg" {
                isolated.push(format!("--instdir={}", self.path("/").display()));
                isolated.push("--force-not-root".to_owned());
            }
        }
        isolated
    }

    fn run_argv(&self, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        let argv = self.isolated(argv);
        let output = Command::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .env("APT_CONFIG", &self.config)
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
        }
    }
}

fn build_deb(repo: &Path, deb: &Deb) {
    let work = tempfile::tempdir().expect("deb work directory");
    let debian = work.path().join("DEBIAN");
    std::fs::create_dir(&debian).expect("DEBIAN");
    std::fs::set_permissions(&debian, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("Debian control directory mode");
    let depends = match deb.depends {
        Some(depends) => format!("Depends: {depends}\n"),
        None => String::new(),
    };
    let control = format!(
        "Package: {package}\nVersion: {version}\nArchitecture: all\nMaintainer: Orbit <orbit@example.invalid>\nDescription: {package}\n{depends}",
        package = deb.package,
        version = deb.version
    );
    std::fs::write(debian.join("control"), control).expect("control");
    let package = repo.join(format!("{}_{}_all.deb", deb.package, deb.version));
    let built = Command::new("dpkg-deb")
        .args(["--root-owner-group", "--build"])
        .arg(work.path())
        .arg(&package)
        .output()
        .expect("dpkg-deb");
    assert!(
        built.status.success(),
        "dpkg-deb: {}",
        String::from_utf8_lossy(&built.stderr)
    );
}

impl System for Archive {
    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn path(&self, value: &str) -> PathBuf {
        self.dir
            .path()
            .join("apt")
            .join(value.trim_start_matches('/'))
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!(
            "package.ensure reads through the clean environment: {argv:?}"
        ))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("package.ensure does not use status: {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        self.run_argv(argv)
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.run_argv(argv)
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }
}

#[test]
fn a_pin_that_would_upgrade_an_unheld_neighbor_is_refused_before_the_host_changes() {
    let archive = Archive::new(
        &[("libneigh", "1.0")],
        &[
            Deb {
                package: "libneigh",
                version: "2.0",
                depends: None,
            },
            Deb {
                package: "widget",
                version: "2.0",
                depends: Some("libneigh (>= 2.0)"),
            },
        ],
    );
    let before = archive.installed();
    let error = package_ensure(&archive, &present("widget", "2.0")).expect_err("neighbor upgrade");
    assert_eq!(error.code, "package.transaction");
    assert_eq!(error.detail, "widget=2.0 would upgrade libneigh");
    assert_eq!(
        archive.installed(),
        before,
        "the disposable root is unchanged"
    );
    let apt: Vec<_> = archive
        .calls
        .borrow()
        .iter()
        .filter(|argv| argv.iter().any(|arg| arg == "/usr/bin/apt-get"))
        .cloned()
        .collect();
    assert!(
        apt.iter()
            .all(|argv| argv.iter().any(|arg| arg == "--simulate")),
        "the install does not run: {apt:?}"
    );
    assert!(
        apt.iter().any(|argv| {
            argv.iter().any(|arg| arg == "--no-remove")
                && argv.last().is_some_and(|pin| pin == "widget=2.0")
        }),
        "simulation uses the install argument list for the pin: {apt:?}"
    );
}

#[test]
fn a_pin_with_no_neighbor_installs_only_that_package() {
    let archive = Archive::new(
        &[],
        &[Deb {
            package: "solo",
            version: "1.0",
            depends: None,
        }],
    );
    assert_eq!(
        package_ensure(&archive, &present("solo", "1.0")).expect("install"),
        1
    );
    let status = archive.installed();
    assert_eq!(status.matches("Package:").count(), 1, "{status}");
    assert!(status.contains("Package: solo\n"), "{status}");
    assert!(status.contains("Version: 1.0\n"), "{status}");
    let apt: Vec<Vec<String>> = archive
        .calls
        .borrow()
        .iter()
        .filter(|argv| argv.iter().any(|arg| arg == "/usr/bin/apt-get"))
        .cloned()
        .collect();
    assert_eq!(apt.len(), 2, "{apt:?}");
    assert!(!apt[1].iter().any(|arg| arg == "--simulate"), "{apt:?}");
    let mut simulated = apt[1].clone();
    let install_at = simulated
        .iter()
        .position(|arg| arg == "install")
        .expect("install");
    simulated.insert(install_at, "--simulate".to_owned());
    assert_eq!(
        apt[0], simulated,
        "simulation uses the install argument list"
    );
    assert_eq!(apt[1].last().map(String::as_str), Some("solo=1.0"));
}

#[test]
fn package_read_returns_presence_exact_coordinate_and_hold() {
    let manager = Manager::new();
    manager.hold("example", "2:1.0~rc1-3");
    let input = json!({"package": "example"});
    assert_eq!(
        serde_json::to_value(package_read(&manager, &input).expect("held")).expect("json"),
        json!({"present": true, "coordinate": "2:1.0~rc1-3", "held": true})
    );
    let absent = package_read(&manager, &json!({"package": "missing"})).expect("absent");
    assert_eq!(
        serde_json::to_value(absent).expect("json"),
        json!({"present": false, "coordinate": null, "held": false})
    );
    assert_eq!(manager.programs(), ["/usr/bin/dpkg-query"; 2]);
    assert!(
        package_read(&manager, &json!({"package": "example*"})).is_err(),
        "no glob"
    );
    assert_eq!(manager.programs().len(), 2);
}

#[test]
fn apt_primitives_use_the_real_resolver_in_a_disposable_root() {
    use crate::{apt_index_refresh, apt_manager_version, apt_plan};

    let archive = Archive::new(
        &[],
        &[
            Deb {
                package: "fixture-app",
                version: "2:1.0-1",
                depends: Some("fixture-lib (= 1.5)"),
            },
            Deb {
                package: "fixture-lib",
                version: "1.5",
                depends: None,
            },
        ],
    );
    // A second source would fail an unscoped update.
    std::fs::write(
        archive.path("/etc/apt/sources.list.d/broken.list"),
        "unreadable source syntax\n",
    )
    .expect("write excluded source");
    assert_eq!(
        apt_index_refresh(
            &archive,
            &json!({"source_list": "/etc/apt/sources.list", "require_package_index": true})
        )
        .expect("scoped refresh"),
        1
    );
    std::fs::remove_file(archive.path("/etc/apt/sources.list.d/broken.list"))
        .expect("remove excluded source");
    let version = apt_manager_version(&archive, &json!({})).expect("APT banner");
    assert!(serde_json::to_value(version).expect("json")["version"]
        .as_str()
        .expect("version")
        .starts_with("apt "));
    let before = archive.installed();
    let plan = apt_plan(
        &archive,
        &json!({"package": "fixture-app", "state": "present"}),
    )
    .expect("real apt plan");
    assert_eq!(
        serde_json::to_value(plan).expect("json"),
        json!({
            "candidate": "2:1.0-1",
            "install": [{"package": "fixture-lib", "version": "1.5"}, {"package": "fixture-app", "version": "2:1.0-1"}],
            "remove": []
        })
    );
    assert_eq!(archive.installed(), before);
}

#[test]
fn apt_apply_installs_and_removes_an_exact_coordinate_in_a_disposable_root() {
    let archive = Archive::new(
        &[("fixture-neighbor", "1.0")],
        &[Deb {
            package: "fixture-app",
            version: "2:1.0-1",
            depends: None,
        }],
    );
    let install = json!({
        "package": "fixture-app",
        "expected": {"coordinate": null, "held": false},
        "desired": {"state": "present", "version": "2:1.0-1"}
    });
    assert_eq!(
        crate::apt_apply(&archive, &install).expect("exact install"),
        1
    );
    let read = || {
        serde_json::to_value(
            package_read(&archive, &json!({"package": "fixture-app"})).expect("package read"),
        )
        .expect("package state")
    };
    assert_eq!(
        read(),
        json!({"present": true, "coordinate": "2:1.0-1", "held": false})
    );

    let remove = json!({
        "package": "fixture-app",
        "expected": {"coordinate": "2:1.0-1", "held": false},
        "desired": {"state": "absent"}
    });
    assert_eq!(
        crate::apt_apply(&archive, &remove).expect("exact removal"),
        1
    );
    assert_eq!(
        read(),
        json!({"present": false, "coordinate": null, "held": false})
    );
    assert!(archive.installed().contains("Package: fixture-neighbor"));
}
