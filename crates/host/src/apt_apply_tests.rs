use std::cell::{Cell, RefCell};
use std::path::Path;

use serde_json::json;

use super::*;

struct Manager {
    root: tempfile::TempDir,
    coordinate: Cell<Option<&'static str>>,
    held: Cell<bool>,
    plan: RefCell<&'static str>,
    dpkg: RefCell<Vec<String>>,
}

impl Manager {
    fn new(coordinate: Option<&'static str>, plan: &'static str) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("var/lib/dpkg")).unwrap();
        std::fs::create_dir_all(root.path().join("var/tmp")).unwrap();
        Self {
            root,
            coordinate: Cell::new(coordinate),
            held: Cell::new(false),
            plan: RefCell::new(plan),
            dpkg: RefCell::default(),
        }
    }

    fn assert_frontend_locked(&self) {
        let error = lock(self, "/var/lib/dpkg/lock-frontend", Instant::now()).unwrap_err();
        assert_eq!(error.code, "apt.lock_unavailable");
    }
}

impl System for Manager {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
        unreachable!()
    }

    fn run(&self, _: u32, _: &[String]) -> Result<String, String> {
        unreachable!()
    }

    fn status(&self, _: u32, _: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        unreachable!()
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "This fake fails immediately if the implementation sends an unexpected command"
    )]
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        self.assert_frontend_locked();
        let program = argv
            .iter()
            .skip(1)
            .find(|arg| arg.starts_with("/usr/bin/"))
            .unwrap();
        Ok(match program.as_str() {
            "/usr/bin/dpkg-query" => self.coordinate.get().map_or_else(String::new, |version| {
                let selection = if self.held.get() { "hold" } else { "install" };
                format!("hello\t{selection} ok installed\t{version}\n")
            }),
            "/usr/bin/apt-get" => (*self.plan.borrow()).to_owned(),
            "/usr/bin/dpkg-deb" => "hello\t2.0\n".to_owned(),
            _ => panic!("unexpected command: {argv:?}"),
        })
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "This fake checks the exact package manager argv in the test"
    )]
    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        self.assert_frontend_locked();
        if argv[4] == "/usr/bin/apt-get" {
            assert_eq!(&argv[5..], ["download", "--", "hello=2.0"]);
            std::fs::write(Path::new(&argv[2]).join("hello.deb"), b"archive").unwrap();
        } else {
            assert_eq!(&argv[3..5], ["DPKG_FRONTEND_LOCKED=true", "/usr/bin/dpkg"]);
            let _database = lock(self, "/var/lib/dpkg/lock", Instant::now()).unwrap();
            self.coordinate.set(if argv[5] == "--remove" {
                None
            } else {
                Some("2.0")
            });
            self.dpkg.replace(argv.to_vec());
        }
        Ok(String::new())
    }
}

#[test]
fn installs_the_verified_archive_with_conffile_retention() {
    let manager = Manager::new(
        None,
        "Inst hello (2.0 stable [amd64])\nConf hello (2.0 stable [amd64])",
    );
    let input = json!({"package":"hello","expected":{"coordinate":null,"held":false},
        "desired":{"state":"present","version":"2.0"}});
    assert_eq!(apt_apply(&manager, &input).unwrap(), 1);
    let argv = manager.dpkg.borrow();
    assert_eq!(&argv[5..8], ["--force-confold", "--install", "--"]);
    assert!(!Path::new(&argv[8]).exists());
    assert_eq!(
        apt_apply(&manager, &input).unwrap_err().code,
        "apt.prior_changed"
    );
}

#[test]
fn a_removal_refuses_drift_holds_and_other_packages_before_dpkg() {
    let manager = Manager::new(Some("1.0"), "Remv hello [1.0]\nRemv dependent [3.0]");
    let mut input = json!({"package":"hello","expected":{"coordinate":"1.0","held":false},
        "desired":{"state":"absent"}});
    manager.held.set(true);
    assert_eq!(
        apt_apply(&manager, &input).unwrap_err().code,
        "apt.prior_changed"
    );
    input["expected"]["held"] = json!(true);
    assert_eq!(
        apt_apply(&manager, &input).unwrap_err().code,
        "package.held"
    );
    manager.held.set(false);
    input["expected"]["held"] = json!(false);
    assert_eq!(
        apt_apply(&manager, &input).unwrap_err().code,
        "apt.plan_changed"
    );
    assert!(manager.dpkg.borrow().is_empty());
    manager.plan.replace("Remv hello [1.0]");
    assert_eq!(apt_apply(&manager, &input).unwrap(), 1);
    assert_eq!(&manager.dpkg.borrow()[5..], ["--remove", "--", "hello"]);
}

#[test]
fn installs_reject_wrong_pins_foreign_architectures_and_unrelated_configure() {
    let manager = Manager::new(Some("1.0"), "");
    let input = json!({"package":"hello","expected":{"coordinate":"1.0","held":false},
        "desired":{"state":"present","version":"2.0"}});
    for plan in [
        "Inst hello (3.0 stable [amd64])",
        "Inst hello:i386 (2.0 stable [i386])",
        "Inst hello (2.0 stable [amd64])\nConf dependent (3.0 stable [amd64])",
        "Inst hello (2.0 stable [amd64])\nPurg hello [1.0]",
        "Inst hello (2.0 stable [amd64])\nInst dependent (3.0 stable [amd64])",
    ] {
        manager.plan.replace(plan);
        assert_eq!(
            apt_apply(&manager, &input).unwrap_err().code,
            "apt.plan_changed"
        );
    }
    assert!(manager.dpkg.borrow().is_empty());
}

#[test]
fn expected_absence_must_be_explicit() {
    let manager = Manager::new(None, "");
    let input = json!({"package":"hello","expected":{"held":false},"desired":{"state":"absent"}});
    assert_eq!(
        apt_apply(&manager, &input).unwrap_err().code,
        "host.input_invalid"
    );
}

#[test]
fn releases_the_database_lock_even_if_a_child_inherited_the_descriptor() {
    let manager = Manager::new(None, "");
    let path = "/var/lib/dpkg/lock";
    let database = lock(&manager, path, Instant::now()).expect("database lock");
    // dup and fork both retain the same open file description.
    let _inherited = database.0.try_clone().expect("duplicate descriptor");
    assert_eq!(
        lock(&manager, path, Instant::now()).unwrap_err().code,
        "apt.lock_unavailable"
    );
    drop(database);
    lock(&manager, path, Instant::now()).expect("dpkg can immediately take the database lock");
}

#[test]
fn lock_conflicts_with_a_package_manager_posix_lock() {
    let manager = Manager::new(None, "");
    let file = File::create(manager.root().join("var/lib/dpkg/lock-frontend")).unwrap();
    rustix::fs::fcntl_lock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    manager.assert_frontend_locked();
    drop(file);
    lock(&manager, "/var/lib/dpkg/lock-frontend", Instant::now()).unwrap();
}

#[test]
fn a_local_archive_requires_its_signed_bytes_and_exact_single_package_plan() {
    let manager = Manager::new(
        None,
        "Inst hello (2.0 local [amd64])\nConf hello (2.0 local [amd64])",
    );
    let archive = manager.root().join("hello.deb");
    std::fs::write(&archive, b"different archive").unwrap();
    let input = json!({"package":"hello","expected":{"coordinate":null,"held":false},
    "desired":{"state":"present","version":"2.0","archive":{
        "path":"/hello.deb","sha256":crate::sha256(b"pinned archive")
    }}});
    assert_eq!(
        apt_apply(&manager, &input).unwrap_err().code,
        "apt.archive_mismatch"
    );
    assert!(manager.dpkg.borrow().is_empty());

    std::fs::write(&archive, b"pinned archive").unwrap();
    manager
        .plan
        .replace("Inst hello (2.0 local [amd64])\nInst other (3.0 archive [amd64])");
    assert_eq!(
        apt_apply(&manager, &input).unwrap_err().code,
        "apt.plan_changed"
    );
    assert!(manager.dpkg.borrow().is_empty());

    manager
        .plan
        .replace("Inst hello (2.0 local [amd64])\nConf hello (2.0 local [amd64])");
    assert_eq!(apt_apply(&manager, &input).unwrap(), 1);
    let argv = manager.dpkg.borrow();
    assert!(argv[8].ends_with("/package.deb"));
    assert!(!Path::new(&argv[8]).exists());
    assert_eq!(std::fs::read(&archive).unwrap(), b"pinned archive");
}
