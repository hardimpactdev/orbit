//! `package.ensure` against a fake package manager. The fake stands in for `dpkg-query`, `apt-cache`, `apt-get` and
//! `dpkg` on the clean command path, so a test never reads the system apt database. It applies the fixed argv to its
//! own package database and the tests record that database.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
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
            "/usr/bin/dpkg-query",
            "/usr/bin/dpkg-query"
        ]
        .map(str::to_owned),
        "the replay reads and does not install again"
    );
    let install = manager
        .calls
        .borrow()
        .iter()
        .find(|argv| argv.iter().any(|arg| arg == "/usr/bin/apt-get"))
        .expect("apt-get")
        .clone();
    assert_eq!(
        install,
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
