use std::fs;
use std::io::{Read, Seek};
use std::os::unix::fs::PermissionsExt;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::*;
use crate::Field;

const FAKE: &str = include_str!("fake_bw.pl");
const SERVER: &str = "https://vault.example.test";
const CLIENT_ID: &str = "user.test-client";
const CLIENT_SECRET: &str = "arbitrary API secret ! @";
const MASTER_PASSWORD: &str = "arbitrary master password ! @";
const SESSION: &str = "dGhyb3dhd2F5LXNlc3Npb24ta2V5";
const ITEM_PASSWORD: &str = "arbitrary item secret ! @";
const COLLECTION: Collection = Collection {
    id: uuid::uuid!("0fba39ac-6402-4eca-95bd-026efa0ec8d4"),
    organization_id: uuid::uuid!("d919624e-16e6-41fc-89f2-459b1e3bd853"),
};
const ITEM_ID: Uuid = uuid::uuid!("bdd72955-68b4-4757-9908-9435d3c4b260");

struct Harness {
    root: TempDir,
    binary: PathBuf,
    runner: BwRunner,
}

impl Harness {
    fn new(mode: &str) -> Self {
        let root = tempfile::tempdir().expect("create test fixture");
        let path = root.path().canonicalize().expect("resolve test fixture");
        let binary = path.join("bw");
        // Another test thread may fork while this one writes. A writable descriptor on `bw` inherited by that child
        // makes exec'ing `bw` fail with ETXTBSY, so the executable's inode is written only by a `cp` child process.
        let source = path.join("bw.src");
        fs::write(&source, FAKE).expect("write fake bw source");
        let copied = std::process::Command::new("cp")
            .arg(&source)
            .arg(&binary)
            .status()
            .expect("copy fake bw fixture");
        assert!(copied.success(), "copy fake bw fixture: {copied}");
        fs::remove_file(&source).expect("remove fake bw source");
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))
            .expect("mark fake bw executable");
        fs::write(path.join("mode"), mode).expect("write fake bw mode");
        let runner = BwRunner::new(&binary, Sha256::digest(FAKE).into(), SERVER)
            .expect("configure fake bw")
            .with_ram_base(&path);
        Self {
            root,
            binary,
            runner,
        }
    }

    fn run<T>(
        &self,
        work: impl FnOnce(&mut dyn Vaultwarden) -> Result<T, Error>,
    ) -> Result<T, Error> {
        // Exercise the real child process and permissions using synthetic input
        // on Macs without a RAM disk provisioned for tests.
        if let Some(base) = std::env::var_os("ORBIT_TEST_BW_RAM_BASE") {
            BwRunner::new(&self.binary, self.runner.expected_sha256, SERVER)?
                .with_ram_base(Path::new(&base))
                .run(work)
        } else {
            self.runner.run_with(ram::private_dir, work)
        }
    }

    fn trace(&self) -> String {
        fs::read_to_string(self.root.path().join("trace")).expect("read fake bw trace")
    }

    fn check_cleanup(&self, before_logout: &[&str]) {
        let trace = self.trace();
        let mut lines = trace.lines();
        assert_eq!(lines.next(), Some("config"));
        let appdata = Path::new(lines.next().expect("record private appdata path"));
        assert!(!appdata.exists());
        let mut commands = before_logout.to_vec();
        commands.push("logout");
        assert_eq!(lines.collect::<Vec<_>>(), commands);
    }
}

fn login_and_unlock(vault: &mut dyn Vaultwarden) -> Result<(), Error> {
    vault.login(ApiKey {
        client_id: CLIENT_ID,
        client_secret: CLIENT_SECRET,
    })?;
    vault.unlock(MASTER_PASSWORD)
}

fn assert_redacted(rendered: &str) {
    assert!(rendered.contains(REDACTED));
    for secret in [
        CLIENT_ID,
        CLIENT_SECRET,
        MASTER_PASSWORD,
        SESSION,
        ITEM_PASSWORD,
    ] {
        assert!(!rendered.contains(secret));
    }
}

#[test]
fn pin_mismatch_refuses_execution() {
    let harness = Harness::new("");
    fs::write(&harness.binary, format!("{FAKE}\n# changed after pinning"))
        .expect("replace test executable contents");
    let outcome = harness.run::<()>(|_| panic!("unverified binary should not start"));
    assert_eq!(outcome, Err(Error::PinMismatch));
    assert!(!harness.root.path().join("trace").exists());
    assert_eq!(
        fs::read_dir(harness.root.path())
            .expect("read test fixture")
            .count(),
        2
    );
}

#[test]
#[cfg(target_os = "macos")]
fn rejects_disk_backed_workdir_and_leaves_no_state() {
    let harness = Harness::new("");
    let outcome = harness
        .runner
        .run::<()>(|_| panic!("test fixture is on disk"));
    assert_eq!(outcome, Err(Error::NonRamDirectory));
    assert_eq!(
        fs::read_dir(harness.root.path())
            .expect("read test fixture")
            .count(),
        2
    );
}

#[test]
fn typed_operations_use_private_appdata_and_env_or_stdin_for_secrets() {
    let harness = Harness::new("");
    let fields = [
        Field::Hidden("password", ITEM_PASSWORD),
        Field::Text("orbit.source", "database/7"),
    ];
    let item = DatabaseItem {
        name: "database",
        notes: ITEM_PASSWORD,
        fields: &fields,
    };
    harness
        .run(|vault| {
            assert_eq!(vault.list(COLLECTION.id), Err(Error::Locked));
            login_and_unlock(vault)?;
            assert_eq!(
                vault.account_email()?.as_str(),
                "service@vault.example.test"
            );
            vault.sync()?;
            assert_eq!(vault.list_collections()?, [COLLECTION]);
            let created = vault.create(COLLECTION, &item)?;
            assert_eq!(created.id, ITEM_ID);
            assert_eq!(created.source.as_deref(), Some("database/7"));
            assert_eq!(created.collection_ids, [COLLECTION.id]);
            assert!(created.matches(&item));
            assert!(!created.matches(&DatabaseItem {
                name: "drift",
                ..item
            }));
            assert_eq!(
                vault.edit(ITEM_ID, COLLECTION.organization_id, &item)?,
                created
            );
            assert_eq!(vault.list(COLLECTION.id)?, std::slice::from_ref(&created));
            assert_eq!(vault.list_trash(COLLECTION.id)?, [created]);
            vault.delete(ITEM_ID)
        })
        .expect("complete typed bw run");
    harness.check_cleanup(&[
        "login", "unlock", "status", "sync", "list", "create", "edit", "list", "list", "delete",
    ]);
    assert_redacted(&format!("{item:?} {fields:?}"));
}

#[test]
fn cleanup_and_redaction_after_command_failure() {
    let harness = Harness::new("login-error");
    let api_key = ApiKey {
        client_id: CLIENT_ID,
        client_secret: CLIENT_SECRET,
    };
    let error = harness
        .run(|vault| vault.login(api_key))
        .expect_err("fake login fails");
    assert_eq!(
        error,
        Error::CommandFailed {
            operation: "login",
            code: Some(42)
        }
    );
    assert_redacted(&error.to_string());
    assert_redacted(&format!("{api_key:?}"));
    for secret in [CLIENT_SECRET, MASTER_PASSWORD, SESSION, ITEM_PASSWORD] {
        assert!(!format!("{error:?}").contains(secret));
    }
    harness.check_cleanup(&["login"]);
}

#[test]
fn cleanup_after_panic() {
    let harness = Harness::new("logout-error");
    let mut logs = tempfile::tempfile().expect("open test trace sink");
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.try_clone().expect("copy trace sink handle"))
        .finish();
    let outcome = tracing::subscriber::with_default(subscriber, || {
        catch_unwind(AssertUnwindSafe(|| {
            let _ = harness.run::<()>(|vault| {
                login_and_unlock(vault).expect("authenticate fake bw");
                panic!("simulated caller panic");
            });
        }))
    });
    assert!(outcome.is_err());
    harness.check_cleanup(&["login", "unlock"]);
    logs.rewind().expect("rewind test trace sink");
    let mut report = String::new();
    logs.read_to_string(&mut report)
        .expect("read test trace sink");
    assert_redacted(&report);
}

#[test]
fn wipes_workdir_even_if_logout_fails() {
    let harness = Harness::new("logout-error");
    let error = harness
        .run(login_and_unlock)
        .expect_err("fake logout fails");
    assert_eq!(
        error,
        Error::CommandFailed {
            operation: "logout",
            code: Some(42)
        }
    );
    assert_redacted(&error.to_string());
    harness.check_cleanup(&["login", "unlock"]);
}

#[test]
fn malformed_item_output_cannot_escape_in_a_parse_error() {
    let harness = Harness::new("malformed-list");
    let error = harness
        .run(|vault| {
            login_and_unlock(vault)?;
            vault.list(COLLECTION.id)
        })
        .expect_err("fake returns a secret instead of a UUID");
    assert_eq!(error, Error::InvalidOutput("list"));
    assert_redacted(&error.to_string());
    let mut item = Item::new(ITEM_ID);
    item.source = Some(ITEM_PASSWORD.into());
    assert_redacted(&format!("{item:?}"));
    harness.check_cleanup(&["login", "unlock", "list"]);
}

#[test]
fn forwards_configured_extra_ca_certs() {
    let harness = Harness::new("extra-ca");
    let ca_path = harness.root.path().join("ca.pem");
    fs::write(&ca_path, "test-ca").expect("write test ca fixture");
    let runner = BwRunner::new(&harness.binary, harness.runner.expected_sha256, SERVER)
        .expect("configure fake bw")
        .with_ram_base(harness.root.path())
        .with_extra_ca_certs(&ca_path);
    let outcome = if let Some(base) = std::env::var_os("ORBIT_TEST_BW_RAM_BASE") {
        runner.with_ram_base(Path::new(&base)).run(login_and_unlock)
    } else {
        runner.run_with(ram::private_dir, login_and_unlock)
    };
    outcome.expect("login with extra CA bundle succeeds");
    harness.check_cleanup(&["login", "unlock"]);
}
