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
const NONCE: &str = "00112233445566778899aabbccddeeff";
const OTHER_NONCE: &str = "ffeeddccbbaa99887766554433221100";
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
}

impl Host {
    fn with_boot() -> Self {
        let host = Self {
            root: tempfile::tempdir().expect("a scratch root"),
            syncs: RefCell::default(),
            marker_at_sync: RefCell::default(),
            reboots: RefCell::default(),
            fail_reboot: Cell::new(false),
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
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected command {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected command {argv:?}"))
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

fn marker_bytes(nonce: &str, boot_id: &str) -> Vec<u8> {
    format!("{nonce}\n{boot_id}\n").into_bytes()
}

fn reboot(host: &Host, nonce: &str) -> Result<Reboot, Failure> {
    machine_reboot(host, &input(), nonce)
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
fn the_marker_is_synced_before_the_reboot_command() {
    let host = Host::with_boot();
    let wanted = marker_bytes(NONCE, BOOT);
    assert_eq!(
        reboot(&host, NONCE).expect("reboot"),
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
fn the_same_nonce_does_not_reboot_again() {
    let host = Host::with_boot();
    assert_eq!(
        reboot(&host, NONCE).expect("first"),
        Reboot::Requested {
            boot_id: BOOT.to_owned()
        }
    );
    let syncs = host.syncs.borrow().len();
    fs::remove_file(host.path(BOOT_ID)).expect("the boot id file is not needed for a repeat");
    assert_eq!(
        reboot(&host, NONCE).expect("repeat"),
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
}

#[test]
fn a_different_nonce_reboots() {
    let host = Host::with_boot();
    reboot(&host, NONCE).expect("first");
    fs::write(host.path(BOOT_ID), format!("{OTHER_BOOT}\n")).expect("a new boot id");
    assert_eq!(
        reboot(&host, OTHER_NONCE).expect("second"),
        Reboot::Requested {
            boot_id: OTHER_BOOT.to_owned()
        }
    );
    assert_eq!(host.reboots.borrow().len(), 2);
    assert_eq!(
        fs::read(host.marker()).expect("marker"),
        marker_bytes(OTHER_NONCE, OTHER_BOOT)
    );
}

#[test]
fn a_failed_marker_write_runs_no_reboot() {
    let host = Host::with_boot();
    let error = machine_reboot(&host, &json!({"marker": "/missing/parent/marker"}), NONCE)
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
        machine_reboot(&host, &json!({"marker": "run/marker"}), NONCE)
            .expect_err("relative")
            .code,
        "host.input_invalid"
    );
    assert_eq!(
        machine_reboot(
            &host,
            &json!({"marker": MARKER, "command": "/bin/reboot"}),
            NONCE
        )
        .expect_err("command")
        .code,
        "host.input_invalid"
    );
    assert_eq!(
        machine_reboot(&host, &input(), "not-a-nonce")
            .expect_err("nonce")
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
        reboot(&host, NONCE).expect_err("command").code,
        "machine.reboot_failed"
    );
    assert_eq!(host.reboots.borrow().len(), 1, "the command was attempted");
    assert_eq!(
        fs::read(host.marker()).expect("marker"),
        marker_bytes(NONCE, BOOT)
    );
    host.fail_reboot.set(false);
    assert_eq!(
        reboot(&host, NONCE).expect("repeat"),
        Reboot::AlreadyRequested {
            boot_id: BOOT.to_owned()
        }
    );
    assert_eq!(
        host.reboots.borrow().len(),
        1,
        "the same nonce does not reboot again"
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
