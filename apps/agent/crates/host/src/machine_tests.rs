//! `machine.boot.read` and `machine.reboot` against a scratch root. The reboot command is the `System::change`
//! seam: the test records its argv and does not run it.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use super::{boot_read, machine_reboot, BootId, Failure, Reboot, System};

const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
const BOOT: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
const OTHER_BOOT: &str = "11111111-2222-3333-4444-555555555555";
/// The order's `operation` value for one step. `signStep` keeps it across sends and mints a new nonce each time.
const STEP: &str = "42:reboot";
const OTHER_STEP: &str = "99:reboot";
const MARKER: &str = "/run/reboot-marker";

struct RebootCall {
    seconds: u32,
    argv: Vec<String>,
    syncs: Vec<PathBuf>,
    marker: Option<Vec<u8>>,
}

struct Host {
    root: tempfile::TempDir,
    syncs: RefCell<Vec<PathBuf>>,
    /// The marker's bytes at the first sync of the marker file.
    marker_at_sync: RefCell<Option<Vec<u8>>>,
    reboots: RefCell<Vec<RebootCall>>,
    fail_reboot: Cell<bool>,
    listing: RefCell<Option<Result<super::Exit, String>>>,
}

impl Host {
    fn with_boot() -> Self {
        let host = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            syncs: RefCell::default(),
            marker_at_sync: RefCell::default(),
            reboots: RefCell::default(),
            fail_reboot: Cell::new(false),
            listing: RefCell::default(),
        };
        let boot = host.path(BOOT_ID);
        fs::create_dir_all(boot.parent().expect("proc")).expect("proc");
        fs::write(&boot, format!("{BOOT}\n")).expect("boot id");
        fs::create_dir_all(host.path("/run")).expect("marker folder");
        host
    }

    fn marker(&self) -> PathBuf {
        self.path(MARKER)
    }
}

impl System for Host {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::ExecBounded(64 * 1024))
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected command {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected command {argv:?}"))
    }

#[expect(clippy::panic_in_result_fn, reason = "This fake checks the exact read command and limits in the test")]
    fn exec_bounded(&self, seconds: u32, argv: &[String], limit: usize) -> Result<super::Exit, String> {
        assert_eq!(seconds, 4);
        assert_eq!(limit, 64 * 1024);
        assert_eq!(argv, ["/usr/bin/systemctl", "--system", "list-units", "--state=failed", "--plain", "--full", "--no-legend", "--no-pager"]);
        self.listing.borrow_mut().take().expect("expected failed-unit read")
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.reboots.borrow_mut().push(RebootCall {
            seconds,
            argv: argv.to_vec(),
            syncs: self.syncs.borrow().clone(),
            marker: fs::read(self.marker()).ok(),
        });
        if self.fail_reboot.get() {
            Err("reboot refused".to_owned())
        } else {
            Ok(String::new())
        }
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected command {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    fn sync_dir(&self, path: &Path) -> std::io::Result<()> {
        if path == self.marker() && self.marker_at_sync.borrow().is_none() {
            *self.marker_at_sync.borrow_mut() = Some(fs::read(path)?);
        }
        self.syncs.borrow_mut().push(path.to_path_buf());
        fs::File::open(path)?.sync_all()
    }
}

fn input() -> serde_json::Value {
    json!({"marker": MARKER})
}

fn marker_bytes(step: &str, boot_id: &str) -> Vec<u8> {
    format!("{step}\n{boot_id}\n").into_bytes()
}

fn reboot(host: &Host, step: &str) -> Result<Reboot, Failure> {
    machine_reboot(host, &input(), step)
}

#[test]
fn boot_read_returns_the_kernel_boot_id() {
    let host = Host::with_boot();
    let path = host.path(BOOT_ID);
    let before = fs::read(&path).expect("boot id");
    assert_eq!(
        boot_read(&host, &json!({})).expect("read"),
        BootId {
            boot_id: BOOT.to_owned()
        }
    );
    assert_eq!(fs::read(&path).expect("unchanged"), before);
    assert_eq!(boot_read(&host, &json!(null)).expect("omitted input"), BootId { boot_id: BOOT.to_owned() });
    assert!(host.reboots.borrow().is_empty(), "a read runs no command");
    assert!(host.syncs.borrow().is_empty(), "a read syncs nothing");
    assert_eq!(
        boot_read(&host, &json!({"boot_id": BOOT}))
            .expect_err("a field")
            .code,
        "host.input_invalid"
    );
    assert_eq!(
        boot_read(&host, &json!([])).expect_err("an array").code,
        "host.input_invalid"
    );
    fs::write(&path, b"not-a-boot-id\n").expect("replace");
    assert_eq!(
        boot_read(&host, &json!({})).expect_err("shape").code,
        "machine.boot_read_failed"
    );
}

#[test]
fn kernel_read_requires_one_bounded_release_line() {
    let host = Host::with_boot();
    let path = host.path("/proc/sys/kernel/osrelease");
    fs::write(&path, b"6.14.0-42-generic\n").expect("release fixture");
    assert_eq!(
        super::kernel_read(&host, &json!({})).expect("read").release,
        "6.14.0-42-generic"
    );
    assert_eq!(
        super::kernel_read(&host, &json!({"path": "/elsewhere"}))
            .expect_err("fixed source")
            .code,
        "host.input_invalid"
    );
    for malformed in [b"6.14\nextra\n".as_slice(), &vec![b'a'; 257]] {
        fs::write(&path, malformed).expect("malformed fixture");
        assert_eq!(
            super::kernel_read(&host, &json!({})).expect_err("malformed").code,
            "machine.kernel_read_failed"
        );
    }
    assert!(host.reboots.borrow().is_empty());
}

#[test]
fn the_marker_is_synced_before_the_reboot_command() {
    let host = Host::with_boot();
    let wanted = marker_bytes(STEP, BOOT);
    assert_eq!(
        reboot(&host, STEP).expect("reboot"),
        Reboot::Requested {
            boot_id: BOOT.to_owned()
        }
    );
    let marker = host.marker();
    let parent = marker.parent().expect("folder").to_path_buf();
    let call = &host.reboots.borrow()[0];
    assert_eq!(call.seconds, 30);
    assert_eq!(
        call.argv,
        ["/usr/bin/systemctl".to_owned(), "reboot".to_owned()]
    );
    let file_at = call
        .syncs
        .iter()
        .position(|path| path == &marker)
        .expect("the file was synced before the command");
    let folder_at = call
        .syncs
        .iter()
        .position(|path| path == &parent)
        .expect("the folder was synced before the command");
    assert!(file_at < folder_at, "the folder sync follows the file sync");
    assert_eq!(
        host.marker_at_sync.borrow().as_deref(),
        Some(wanted.as_slice())
    );
    assert_eq!(call.marker.as_deref(), Some(wanted.as_slice()));
    assert_eq!(fs::read(&marker).expect("marker"), wanted);
}

#[test]
fn a_lost_receipt_and_a_fresh_delivery_of_the_same_step_reboots_once() {
    let host = Host::with_boot();
    assert_eq!(
        reboot(&host, STEP).expect("first delivery"),
        Reboot::Requested {
            boot_id: BOOT.to_owned()
        }
    );
    let syncs = host.syncs.borrow().len();
    // The receipt never arrived, so the journal is gone with the reboot. The next send is signed
    // again: a new nonce, the same step. The primitive compares only that reference.
    fs::write(host.path(BOOT_ID), format!("{OTHER_BOOT}\n")).expect("a later boot id");
    assert_eq!(
        reboot(&host, STEP).expect("newly signed delivery"),
        Reboot::AlreadyRequested {
            boot_id: BOOT.to_owned()
        }
    );
    assert_eq!(
        host.reboots.borrow().len(),
        1,
        "the reboot command ran once"
    );
    assert_eq!(host.syncs.borrow().len(), syncs, "a repeat writes nothing");
    assert_eq!(
        fs::read(host.marker()).expect("marker"),
        marker_bytes(STEP, BOOT),
        "the original boot id stays for reconciliation"
    );
}

#[test]
fn a_different_step_reference_reboots() {
    let host = Host::with_boot();
    reboot(&host, STEP).expect("first");
    fs::write(host.path(BOOT_ID), format!("{OTHER_BOOT}\n")).expect("a new boot id");
    assert_eq!(
        reboot(&host, OTHER_STEP).expect("second"),
        Reboot::Requested {
            boot_id: OTHER_BOOT.to_owned()
        }
    );
    assert_eq!(host.reboots.borrow().len(), 2);
    assert_eq!(
        fs::read(host.marker()).expect("marker"),
        marker_bytes(OTHER_STEP, OTHER_BOOT)
    );
}

#[test]
fn a_failed_marker_write_runs_no_reboot() {
    let host = Host::with_boot();
    let error = machine_reboot(&host, &json!({"marker": "/missing/parent/marker"}), STEP)
        .expect_err("missing folder");
    assert_eq!(error.code, "machine.reboot_failed");
    assert!(
        host.reboots.borrow().is_empty(),
        "the reboot command did not run"
    );
    assert!(
        host.syncs.borrow().is_empty(),
        "a failed write syncs nothing"
    );
    assert_eq!(
        machine_reboot(&host, &json!({"marker": "run/marker"}), STEP)
            .expect_err("relative")
            .code,
        "host.input_invalid"
    );
    assert_eq!(
        machine_reboot(
            &host,
            &json!({"marker": MARKER, "command": "/bin/reboot"}),
            STEP
        )
        .expect_err("command")
        .code,
        "host.input_invalid"
    );
    let long = "a".repeat(129);
    assert_eq!(
        machine_reboot(&host, &input(), &long)
            .expect_err("long")
            .code,
        "host.input_invalid"
    );
    assert_eq!(
        machine_reboot(&host, &input(), "42/reboot")
            .expect_err("step")
            .code,
        "host.input_invalid"
    );
    assert!(
        host.reboots.borrow().is_empty(),
        "a refused input runs no command"
    );
}

#[test]
fn a_failed_reboot_command_leaves_the_marker() {
    let host = Host::with_boot();
    host.fail_reboot.set(true);
    assert_eq!(
        reboot(&host, STEP).expect_err("command").code,
        "machine.reboot_failed"
    );
    assert_eq!(host.reboots.borrow().len(), 1, "the command was attempted");
    assert_eq!(
        fs::read(host.marker()).expect("marker"),
        marker_bytes(STEP, BOOT)
    );
    host.fail_reboot.set(false);
    assert_eq!(
        reboot(&host, STEP).expect("repeat"),
        Reboot::AlreadyRequested {
            boot_id: BOOT.to_owned()
        }
    );
    assert_eq!(
        host.reboots.borrow().len(),
        1,
        "the same step does not reboot again"
    );
}

#[test]
fn the_reboot_receipt_is_not_an_empty_success() {
    let requested = serde_json::to_value(Reboot::Requested {
        boot_id: BOOT.to_owned(),
    })
    .expect("json");
    let again = serde_json::to_value(Reboot::AlreadyRequested {
        boot_id: BOOT.to_owned(),
    })
    .expect("json");
    assert_eq!(requested, json!({"state": "requested", "boot_id": BOOT}));
    assert_eq!(
        again,
        json!({"state": "already_requested", "boot_id": BOOT})
    );
}

#[test]
fn file_stat_distinguishes_absence_from_unavailable_metadata() {
    use std::fs::FileTimes;
    use std::time::UNIX_EPOCH;

    let host = Host::with_boot();
    let input = json!({"path": MARKER});
    assert_eq!(super::file_stat(&host, &input), Ok(super::FileStat::Absent));
    fs::create_dir(host.path("/var")).unwrap();
    std::os::unix::fs::symlink("../run", host.path("/var/run")).unwrap();
    let alias = json!({"path": "/var/run/reboot-marker"});
    assert_eq!(super::file_stat(&host, &alias), Ok(super::FileStat::Absent));
    let file = fs::File::create(host.marker()).unwrap();
    file.set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(1_750_000_000))).unwrap();
    assert_eq!(super::file_stat(&host, &input), Ok(super::FileStat::Present { mtime_unix_seconds: 1_750_000_000 }));
    assert_eq!(super::file_stat(&host, &alias), super::file_stat(&host, &input));
    fs::remove_file(host.marker()).unwrap();
    std::os::unix::fs::symlink("missing", host.marker()).unwrap();
    assert_eq!(super::file_stat(&host, &input).unwrap_err().code, "file.stat_failed");
    assert_eq!(super::file_stat(&host, &json!({"path": "/missing/marker"})).unwrap_err().code, "file.stat_failed");
    assert_eq!(super::file_stat(&host, &json!({"path": "/run/../marker"})).unwrap_err().code, "host.input_invalid");
}

#[test]
fn failed_unit_read_refuses_timeout_and_capture_failure() {
    let host = Host::with_boot();
    let input = json!({"timeout_seconds": 4});
    for exit in [
        Ok(super::Exit { code: Some(124), ..super::Exit::default() }),
        Err("stdout limit exceeded".to_owned()),
    ] {
        host.listing.replace(Some(exit));
        assert_eq!(super::unit_failed_list(&host, &input).unwrap_err().code, "systemd.unit_failed_list_failed");
    }
    assert_eq!(
        super::unit_failed_list(&host, &json!({"timeout_seconds": 0})).unwrap_err().code,
        "host.input_invalid",
    );
}

#[test]
fn failed_unit_read_names_an_unreachable_system_bus() {
    let host = Host::with_boot();
    let input = json!({"timeout_seconds": 4});
    host.listing.replace(Some(Ok(super::Exit { code: Some(1), stdout: Vec::new(), stderr: b"systemd bus unreachable".to_vec() })));
    let failure = super::unit_failed_list(&host, &input).unwrap_err();
    assert_eq!((failure.code, failure.detail.as_str()), ("systemd.unit_failed_list_failed", "systemd bus unreachable"));
    host.listing.replace(Some(Ok(super::Exit { code: Some(1), stdout: Vec::new(), stderr: b"Access denied".to_vec() })));
    let failure = super::unit_failed_list(&host, &input).unwrap_err();
    assert_eq!(failure.detail, "cannot read a complete failed-unit listing");
}
