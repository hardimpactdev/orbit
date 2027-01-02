//! The agent Tool's write against an agent folder and a fake downloader; `tar` runs for real.

use std::cell::RefCell;
use std::time::Duration;

use orbit_host::download::Download;
use serde_json::json;

use super::*;

/// Serves `tarball` to the release downloader and runs `tar`.
#[derive(Default)]
struct Fake {
    tarball: RefCell<Option<Vec<u8>>>,
    downloads: RefCell<usize>,
}

impl System for Fake {
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected read {argv:?}"))
    }

    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        assert_eq!(argv[0], "/usr/bin/tar", "{argv:?}");
        let out = std::process::Command::new("/usr/bin/tar")
            .args(&argv[1..])
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::new())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    }

    fn download(&self, _: &Download<'_>, output: &Path) -> Result<(), String> {
        *self.downloads.borrow_mut() += 1;
        let tarball = self.tarball.borrow();
        let bytes = tarball.as_deref().ok_or("unexpected HTTP status 404")?;
        fs::write(output, bytes).map_err(|error| error.to_string())
    }
}

/// A `.tar.gz` holding `orbit-agent` with `body`, and its SHA-256.
fn tarball(body: &str) -> (Vec<u8>, String) {
    let dir = std::env::temp_dir().join(format!("orbit-agent-tar-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    let binary = dir.join("orbit-agent");
    fs::write(&binary, body).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
    let out = dir.join("out.tar.gz");
    assert!(
        std::process::Command::new("/usr/bin/tar")
            .arg("-czf")
            .arg(&out)
            .arg("-C")
            .arg(&dir)
            .arg("orbit-agent")
            .status()
            .unwrap()
            .success()
    );
    let bytes = fs::read(&out).unwrap();
    let _ = fs::remove_dir_all(&dir);
    use sha2::Digest as _;
    let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
    (bytes, sha)
}

/// A node whose agent folder has `v1` current and running.
struct Box_ {
    node: Node,
}

impl Box_ {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!("orbit-agent-tool-{}", Uuid::new_v4()));
        let runtime = base.join("agent");
        fs::create_dir_all(runtime.join("v1/bin")).unwrap();
        let binary = runtime.join("source");
        fs::write(&binary, "v1 binary").unwrap();
        runtime::build(&runtime, "v1", &binary, &[]).unwrap();
        runtime::flip(&runtime, "v1").unwrap();
        Self {
            node: Node {
                runtime,
                unit: "orbit-agent.service".into(),
                state: base.join("state"),
                swap_unit: "orbit-agent-install".into(),
            },
        }
    }
    fn exe(&self) -> PathBuf {
        runtime::agent(&self.node.runtime, "v1")
    }
    fn root(&self) -> &Path {
        &self.node.runtime
    }
}

impl Drop for Box_ {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.node.runtime.parent().unwrap());
    }
}

fn tool(version: &str, sha: &str) -> ToolInput {
    serde_json::from_value(json!({
        "manager": "agent", "package": "orbit-agent", "desired_version": version, "package_owned": true,
        "release": {"url": "https://github.com/hardimpactdev/orbit/releases/download/x/orbit-agent.tar.gz",
                    "sha256": sha, "source": "orbit-agent"},
    }))
    .unwrap()
}

/// The binary check of a platform that checks nothing beyond the digest.
fn no_check(_: &Path) -> Result<(), ToolError> {
    Ok(())
}

fn only_entries(root: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[test]
fn builds_the_pin_next_to_the_running_version_and_flips_nothing() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha), no_check);
    assert!(matches!(
        staged,
        Ok(Staged::Ready {
            ref previous,
            previous_mode: runtime::ActivationMode::Versioned,
            target_mode: runtime::ActivationMode::Versioned,
            ..
        }) if previous == "v1"
    ));
    assert_eq!(
        fs::read_to_string(runtime::agent(b.root(), "v2")).unwrap(),
        "v2 binary"
    );
    assert_eq!(
        runtime::marker(b.root(), "v2", ".orbit-sha256"),
        Some(sha.clone())
    );
    assert_eq!(
        runtime::marker(b.root(), "v2", ".orbit-version").as_deref(),
        Some("v2")
    );
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
    // No scratch folder is left behind.
    assert_eq!(only_entries(b.root()), ["current", "v1", "v2"]);
}

#[test]
fn a_pin_that_already_runs_is_unchanged_and_downloads_nothing() {
    let b = Box_::new();
    let fake = Fake::default();
    fs::write(
        b.root().join("v1/.orbit-sha256"),
        format!("{}\n", "a".repeat(64)),
    )
    .unwrap();
    let staged = prepare(
        &fake,
        &b.node,
        &b.exe(),
        &tool("v1", &"a".repeat(64)),
        no_check,
    );
    assert_eq!(
        staged,
        Ok(Staged::Unchanged {
            version: "v1".into()
        })
    );
    assert_eq!(*fake.downloads.borrow(), 0);
    let err = prepare(
        &fake,
        &b.node,
        &b.exe(),
        &tool("v1", &"b".repeat(64)),
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_version_conflict");
}

#[test]
fn a_bootstrapped_version_is_recorded_when_its_binary_is_the_pin() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v1 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v1", &sha), no_check);
    assert_eq!(
        staged,
        Ok(Staged::Unchanged {
            version: "v1".into()
        })
    );
    assert_eq!(runtime::marker(b.root(), "v1", ".orbit-sha256"), Some(sha));
    assert_eq!(only_entries(b.root()), ["current", "v1"]);

    let other = Box_::new();
    let (bytes, sha) = tarball("another v1");
    *fake.tarball.borrow_mut() = Some(bytes);
    let err = prepare(
        &fake,
        &other.node,
        &other.exe(),
        &tool("v1", &sha),
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_version_conflict");
    assert_eq!(runtime::marker(other.root(), "v1", ".orbit-sha256"), None);
}

#[test]
fn a_tarball_that_is_not_the_pin_is_refused_before_it_is_unpacked() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, _) = tarball("tampered");
    *fake.tarball.borrow_mut() = Some(bytes);
    let (_, sha) = tarball("v2 binary");
    let err = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha), no_check).unwrap_err();
    assert_eq!(err.code, "tool.release_checksum_mismatch");
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
}

#[test]
fn a_binary_the_platform_refuses_is_never_built_in() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let err = prepare(
        &fake,
        &b.node,
        &b.exe(),
        &tool("v2", &sha),
        |binary: &Path| {
            assert_eq!(fs::read_to_string(binary).unwrap(), "v2 binary");
            Err(ToolError::new("tool.agent_signature_invalid", "unsigned"))
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_signature_invalid");
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
}

#[test]
fn a_failed_download_changes_nothing() {
    let b = Box_::new();
    let err = prepare(
        &Fake::default(),
        &b.node,
        &b.exe(),
        &tool("v2", &"a".repeat(64)),
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.release_download_failed");
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
}

#[test]
fn a_tarball_without_the_agent_is_refused() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let mut input = tool("v2", &sha);
    input.release.as_mut().unwrap().source = "bin/orbit-agent".into();
    let err = prepare(&fake, &b.node, &b.exe(), &input, no_check).unwrap_err();
    assert_eq!(err.code, "tool.release_layout_mismatch");
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
}

#[test]
fn refuses_an_agent_outside_the_runtime_folder_and_a_drifted_current() {
    let b = Box_::new();
    let fake = Fake::default();
    let err = prepare(
        &fake,
        &b.node,
        Path::new("/usr/local/bin/orbit-agent"),
        &tool("v2", &"a".repeat(64)),
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_not_in_runtime");

    fs::create_dir_all(b.root().join("v2/bin")).unwrap();
    fs::remove_file(b.root().join("current")).unwrap();
    std::os::unix::fs::symlink("v2", b.root().join("current")).unwrap();
    let err = prepare(
        &fake,
        &b.node,
        &b.exe(),
        &tool("v2", &"a".repeat(64)),
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_runtime_drift");
    assert_eq!(*fake.downloads.borrow(), 0);
}

#[test]
fn checks_the_pin() {
    let b = Box_::new();
    let fake = Fake::default();
    let sha = "a".repeat(64);
    let with = |f: &dyn Fn(&mut serde_json::Value)| {
        let mut value = serde_json::to_value(json!({
            "manager": "agent", "package": "orbit-agent", "desired_version": "v2", "package_owned": true,
            "release": {"url": "https://example.test/a.tar.gz", "sha256": sha, "source": "orbit-agent"},
        }))
        .unwrap();
        f(&mut value);
        let input: ToolInput = serde_json::from_value(value).unwrap();
        prepare(&fake, &b.node, &b.exe(), &input, no_check).unwrap_err()
    };
    assert_eq!(
        with(&|v| v["package"] = json!("conn-server")).code,
        "tool.package_invalid"
    );
    assert_eq!(
        with(&|v| v["release"] = json!(null)).code,
        "tool.release_invalid"
    );
    assert_eq!(
        with(&|v| v["desired_version"] = json!(null)).code,
        "tool.release_invalid"
    );
    assert_eq!(
        with(&|v| v["desired_version"] = json!("current")).code,
        "tool.release_invalid"
    );
    assert_eq!(
        with(&|v| v["release"]["unit"] = json!("x.service")).code,
        "tool.release_invalid"
    );
    assert_eq!(
        with(&|v| v["release"]["url"] = json!("http://example.test/a.tar.gz")).code,
        "tool.release_invalid"
    );
    assert_eq!(
        with(&|v| v["release"]["sha256"] = json!("A".repeat(64))).code,
        "tool.release_invalid"
    );
    assert_eq!(*fake.downloads.borrow(), 0);
}

#[test]
fn the_agent_tool_cannot_be_removed() {
    let err = core_refusal();
    assert_eq!(err.code, "tool.core");
    assert!(is_agent(&tool("v1", &"a".repeat(64))));
}

#[test]
fn a_prepared_swap_is_taken_once() {
    let plan = swap::Plan {
        id: Uuid::new_v4(),
        root: "/opt/orbit-agent".into(),
        version: "v2".into(),
        previous: "v1".into(),
        unit: "orbit-agent.service".into(),
        state: "/var/lib/orbit/agent".into(),
        target_mode: runtime::ActivationMode::Versioned,
        previous_mode: runtime::ActivationMode::Versioned,
        target_binary_sha256: None,
        previous_binary_sha256: None,
        recovery_version: None,
    };
    PENDING.with(|p| *p.borrow_mut() = Some(plan.clone()));
    assert_eq!(take_pending(), Some(plan));
    assert_eq!(take_pending(), None);
}

fn plan_for(b: &Box_, version: &str) -> swap::Plan {
    swap::Plan {
        id: Uuid::new_v4(),
        root: b.node.runtime.clone(),
        version: version.into(),
        previous: "v1".into(),
        unit: b.node.unit.clone(),
        state: b.node.state.clone(),
        target_mode: runtime::ActivationMode::Versioned,
        previous_mode: runtime::ActivationMode::Versioned,
        target_binary_sha256: None,
        previous_binary_sha256: None,
        recovery_version: None,
    }
}

/// Two installs each keep their own plan file, so a second plan never overwrites the plan a swap
/// is about to read, and the swap command names its own plan's file.
#[test]
fn each_plan_has_its_own_file_and_the_swap_reads_that_file() {
    let b = Box_::new();
    let (first, second) = (plan_for(&b, "v2"), plan_for(&b, "v3"));
    for plan in [&first, &second] {
        write_json(&plan_path(&b.node.state, plan.id), plan).unwrap();
    }
    let a = plan_path(&b.node.state, first.id);
    let c = plan_path(&b.node.state, second.id);
    assert_ne!(a, c);
    let read =
        |path: &Path| serde_json::from_slice::<swap::Plan>(&fs::read(path).unwrap()).unwrap();
    assert_eq!(read(&a), first);
    assert_eq!(read(&c), second);

    #[cfg(target_os = "linux")]
    {
        let command = systemd::swap_command(&b.node, &first);
        let args: Vec<_> = command.get_args().map(|a| a.to_owned()).collect();
        assert_eq!(args.last().map(PathBuf::from), Some(a.clone()));
        assert_eq!(args[args.len() - 2], SWAP_ARG);
    }
}

/// A swap that cannot start records the failure under its install id and removes its plan file;
/// another plan's file stays.
#[test]
fn a_swap_that_cannot_start_records_why_and_removes_only_its_plan() {
    let b = Box_::new();
    let (failed, other) = (plan_for(&b, "v2"), plan_for(&b, "v3"));
    for plan in [&failed, &other] {
        write_json(&plan_path(&b.node.state, plan.id), plan).unwrap();
    }
    let started = start_with(&b.node, &failed, Command::new("swap-start"), |_| {
        Err(io::Error::new(io::ErrorKind::NotFound, "no systemd-run"))
    });
    assert!(!started);
    assert!(!plan_path(&b.node.state, failed.id).exists());
    assert!(plan_path(&b.node.state, other.id).exists());
    let record: InstallRecord =
        serde_json::from_slice(&fs::read(record_path(&b.node.state)).unwrap()).unwrap();
    assert_eq!(record.id, failed.id);
    assert_eq!(record.outcome, InstallOutcome::RolledBack);
    assert_eq!(
        record.error_code.as_deref(),
        Some("tool.agent_swap_start_failed")
    );

    // A started swap keeps its plan file: the swap reads it and removes it when it ends.
    let ok = start_with(&b.node, &other, Command::new("swap-start"), |_| {
        use std::os::unix::process::ExitStatusExt as _;
        Ok(std::process::ExitStatus::from_raw(0))
    });
    assert!(ok);
    assert!(plan_path(&b.node.state, other.id).exists());
}

/// The sweep removes the legacy shared plan file and old plan files, never a fresh one.
#[test]
fn the_sweep_removes_only_orphaned_plans() {
    let b = Box_::new();
    fs::create_dir_all(&b.node.state).unwrap();
    let fresh = plan_for(&b, "v2");
    let stale = plan_for(&b, "v3");
    write_json(&plan_path(&b.node.state, fresh.id), &fresh).unwrap();
    write_json(&plan_path(&b.node.state, stale.id), &stale).unwrap();
    let old = std::time::SystemTime::now() - ORPHAN_PLAN_AGE - Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(plan_path(&b.node.state, stale.id))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let legacy = b.node.state.join(LEGACY_PLAN);
    fs::write(&legacy, "{}").unwrap();
    let record = record_path(&b.node.state);
    fs::write(&record, "{}").unwrap();

    let mut removed = sweep_plans(&b.node.state);
    removed.sort();
    let mut expected = vec![legacy.clone(), plan_path(&b.node.state, stale.id)];
    expected.sort();
    assert_eq!(removed, expected);
    assert!(plan_path(&b.node.state, fresh.id).exists());
    assert!(record.exists(), "the sweep touched the install record");
}

#[test]
fn active_swap_guard_blocks_concurrent_swap_until_released_or_abandoned() {
    let _busy = BUSY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let b = Box_::new();
    let first = plan_for(&b, "v2");
    let other_id = Uuid::new_v4();
    *active_swap() = Some(first.id);
    // Releasing a different id does not clear the active swap.
    release_swap(other_id);
    assert_eq!(*active_swap(), Some(first.id));
    // Abandoning the active swap clears it.
    abandon(&b.node, &first, "tool.agent_swap_start_failed", "failed");
    assert_eq!(*active_swap(), None);
}

/// A pin whose folder is the running folder under another name (`V1` for `v1` on case-insensitive APFS, or a link)
/// is refused before anything is downloaded or removed.
#[test]
fn a_version_aliasing_the_running_folder_never_replaces_it() {
    let b = Box_::new();
    // On a case-insensitive file system `V1` is already `v1`; elsewhere a link makes the same alias.
    if fs::metadata(b.root().join("V1")).is_err() {
        std::os::unix::fs::symlink("v1", b.root().join("V1")).unwrap();
    }
    let fake = Fake::default();
    let (bytes, sha) = tarball("V1 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let error = prepare(&fake, &b.node, &b.exe(), &tool("V1", &sha), no_check).unwrap_err();
    assert_eq!(error.code, "tool.agent_version_conflict");
    assert_eq!(*fake.downloads.borrow(), 0);
    assert_eq!(
        fs::read_to_string(runtime::agent(b.root(), "v1")).unwrap(),
        "v1 binary"
    );
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
}

fn swapping(b: &Box_, version: &str) -> InstallRecord {
    fs::create_dir_all(&b.node.state).unwrap();
    let record = InstallRecord {
        id: Uuid::new_v4(),
        version: version.into(),
        previous: "v1".into(),
        outcome: InstallOutcome::Swapping,
        error: None,
        error_code: None,
        busy_reason: None,
        at: Utc::now(),
    };
    write_json(&record_path(&b.node.state), &record).unwrap();
    record
}

fn record_of(b: &Box_) -> InstallRecord {
    serde_json::from_slice(&fs::read(record_path(&b.node.state)).unwrap()).unwrap()
}

#[test]
fn startup_recovers_a_plan_without_a_swapping_record_only_after_the_swap_stops() {
    let b = Box_::new();
    let plan = plan_for(&b, "v2");
    let file = plan_path(&b.node.state, plan.id);
    write_json(&file, &plan).unwrap();
    let receipt = record_path(&b.node.state);

    assert_eq!(recover_with(&b.node, Some("v1"), || true), None);
    assert!(file.exists());
    assert!(!receipt.exists());

    // A failed recovery write must leave the plan for the next startup.
    let failed = recover_with(&b.node, Some("v1"), || {
        fs::create_dir(&receipt).unwrap();
        false
    });
    assert_eq!(failed, None);
    assert!(file.exists());
    fs::remove_dir(&receipt).unwrap();

    let settled = recover_with(&b.node, Some("v1"), || false).unwrap();
    assert_eq!(settled.id, plan.id);
    assert_eq!(settled.version, plan.version);
    assert_eq!(settled.outcome, InstallOutcome::RolledBack);
    assert_eq!(settled.error_code.as_deref(), Some(INTERRUPTED));
    assert_eq!(record_of(&b), settled);
    assert!(!file.exists());
}

#[test]
fn only_a_newer_plan_can_supersede_a_terminal_receipt() {
    let b = Box_::new();
    let mut previous = swapping(&b, "v2");
    previous.outcome = InstallOutcome::RolledBack;
    let receipt = record_path(&b.node.state);
    write_json(&receipt, &previous).unwrap();
    let plan = swap::Plan {
        previous: "v2".into(),
        ..plan_for(&b, "v1")
    };
    let file = plan_path(&b.node.state, plan.id);
    write_json(&file, &plan).unwrap();
    let backdate = |path: &Path| {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
    };
    backdate(&file);
    assert_eq!(recover_with(&b.node, Some("v1"), || false), None);
    assert_eq!(record_of(&b), previous);

    backdate(&receipt);
    write_json(&file, &plan).unwrap();
    let settled = recover_with(&b.node, Some("v1"), || false).unwrap();
    assert_eq!(settled.id, plan.id);
    assert_eq!(settled.outcome, InstallOutcome::Installed);
    assert_eq!(record_of(&b), settled);
    assert!(!file.exists());
}

#[test]
fn an_interrupted_swap_whose_version_runs_is_installed_on_startup() {
    let b = Box_::new();
    let record = swapping(&b, "v1");
    let file = plan_path(&b.node.state, record.id);
    write_json(
        &file,
        &swap::Plan {
            id: record.id,
            ..plan_for(&b, "v1")
        },
    )
    .unwrap();
    let settled = recover_with(&b.node, Some("v1"), || false).unwrap();
    assert!(!file.exists());
    assert_eq!(settled.outcome, InstallOutcome::Installed);
    assert_eq!((settled.id, settled.error.as_deref()), (record.id, None));
    assert_eq!(record_of(&b), settled);
}

#[test]
fn an_interrupted_swap_whose_previous_version_runs_is_rolled_back_on_startup() {
    let b = Box_::new();
    let binary = b.root().join(".v2");
    fs::write(&binary, "v2 binary").unwrap();
    runtime::build(b.root(), "v2", &binary, &[]).unwrap();
    // The reboot came after the flip: `current` names the unverified version.
    runtime::flip(b.root(), "v2").unwrap();
    swapping(&b, "v2");
    let settled = recover_with(&b.node, Some("v1"), || false).unwrap();
    assert_eq!(settled.outcome, InstallOutcome::RolledBack);
    assert_eq!(settled.error_code.as_deref(), Some(INTERRUPTED));
    assert!(
        settled
            .error
            .as_deref()
            .unwrap()
            .contains("interrupted swap recovered on startup")
    );
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
    assert_eq!(record_of(&b), settled);
}

#[test]
fn a_swap_that_still_runs_keeps_its_record() {
    let b = Box_::new();
    let record = swapping(&b, "v2");
    assert_eq!(recover_with(&b.node, Some("v1"), || true), None);
    assert_eq!(record_of(&b), record);
    // A settled record is never touched again.
    let settled = recover_with(&b.node, Some("v1"), || false).unwrap();
    assert_eq!(recover_with(&b.node, Some("v1"), || false), None);
    assert_eq!(record_of(&b), settled);
}

#[test]
fn macos_signature_policy_gates_new_candidates_before_activation() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 signed binary");
    *fake.tarball.borrow_mut() = Some(bytes);

    // An ad-hoc candidate with a valid tarball SHA-256 is refused before runtime::build.
    let err = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha), |binary| {
        macos_signature::verify_binary_with(
            binary,
            macos_signature::test_support::TEST_TEAM_ID,
            |_| {
                macos_signature::test_support::fail(
                    3,
                    "test-requirement: code failed to satisfy specified code requirement(s)",
                )
            },
        )
    })
    .unwrap_err();
    assert_eq!(err.code, macos_signature::SIGNATURE_INVALID);
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));

    // A candidate with extra entitlements is also refused before runtime::build.
    let err = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha), |binary| {
        macos_signature::verify_binary_with(
            binary,
            macos_signature::test_support::TEST_TEAM_ID,
            macos_signature::test_support::valid_runner(
                binary,
                "<plist version=\"1.0\"><dict><key>com.apple.security.cs.allow-jit</key><true/></dict></plist>",
            ),
        )
    })
    .unwrap_err();
    assert_eq!(err.code, macos_signature::SIGNATURE_INVALID);
    assert_eq!(only_entries(b.root()), ["current", "v1"]);

    // A properly signed Developer ID Application candidate stages cleanly without flipping current.
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha), |binary| {
        macos_signature::verify_binary_with(
            binary,
            macos_signature::test_support::TEST_TEAM_ID,
            macos_signature::test_support::valid_runner(binary, ""),
        )
    });
    assert!(matches!(
        staged,
        Ok(Staged::Ready {
            ref previous,
            previous_mode: runtime::ActivationMode::Versioned,
            target_mode: runtime::ActivationMode::Versioned,
            ..
        }) if previous == "v1"
    ));
    assert_eq!(only_entries(b.root()), ["current", "v1", "v2"]);
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
    assert_eq!(
        runtime::marker(b.root(), "v2", SHA256_MARKER),
        Some(sha.clone())
    );
}

#[test]
fn existing_adhoc_predecessor_stays_unchanged_and_remains_rollback_target_on_first_failure() {
    let b = Box_::new();
    fs::create_dir_all(&b.node.state).unwrap();
    let fake = Fake::default();

    // 1. Existing running ad-hoc v1 is never re-verified when pinned to itself.
    let (v1_bytes, v1_sha) = tarball("v1 binary");
    *fake.tarball.borrow_mut() = Some(v1_bytes);
    let unchanged = prepare(&fake, &b.node, &b.exe(), &tool("v1", &v1_sha), |_| {
        panic!("running predecessor must not be rejected by new-candidate verification")
    });
    assert_eq!(
        unchanged,
        Ok(Staged::Unchanged {
            version: "v1".into()
        })
    );

    // 2. Stage a valid signed v2 candidate alongside ad-hoc v1.
    let (v2_bytes, v2_sha) = tarball("v2 signed binary");
    *fake.tarball.borrow_mut() = Some(v2_bytes);
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v2", &v2_sha), |binary| {
        macos_signature::verify_binary_with(
            binary,
            macos_signature::test_support::TEST_TEAM_ID,
            macos_signature::test_support::valid_runner(binary, ""),
        )
    });
    assert!(matches!(
        staged,
        Ok(Staged::Ready {
            ref previous,
            previous_mode: runtime::ActivationMode::Versioned,
            target_mode: runtime::ActivationMode::Versioned,
            ..
        }) if previous == "v1"
    ));

    // 3. When v2 fails its health check during swap, rollback restores ad-hoc predecessor v1.
    let plan = plan_for(&b, "v2");
    let mut host = FirstFailureHost::new(&b);
    let record = swap::run(&plan, &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::RolledBack);
    assert_eq!(
        record.error_code.as_deref(),
        Some("tool.agent_health_check_failed")
    );
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
    assert_eq!(host.restarts, ["v2", "v1"]);
}

/// A Linux host on which only `v1` starts, so an update to any other version rolls back.
struct FirstFailureHost {
    root: PathBuf,
    start: std::time::Instant,
    elapsed: Duration,
    pid: u32,
    running: Option<String>,
    restarts: Vec<String>,
}

impl FirstFailureHost {
    fn new(b: &Box_) -> Self {
        Self {
            root: b.root().to_path_buf(),
            start: std::time::Instant::now(),
            elapsed: Duration::ZERO,
            pid: 100,
            running: Some("v1".into()),
            restarts: Vec::new(),
        }
    }
}

impl swap::Host for FirstFailureHost {
    fn restart(&mut self, _unit: &str) -> bool {
        let current = runtime::current(&self.root).unwrap().unwrap();
        self.restarts.push(current.clone());
        self.pid += 1;
        self.running = (current == "v1").then_some(current);
        true
    }
    fn main_pid(&mut self, _unit: &str) -> Option<u32> {
        Some(self.pid)
    }
    fn active(&mut self, _unit: &str) -> bool {
        self.running.is_some()
    }
    fn exe(&mut self, _pid: u32) -> Option<PathBuf> {
        self.running
            .as_deref()
            .map(|ver| runtime::agent(&self.root, ver))
    }
    fn health(&mut self) -> Option<Health> {
        self.running.clone().map(|version| Health {
            pid: self.pid,
            runtime_version: Some(version),
            sent_at: Utc::now(),
            sha256: None,
            exe: None,
        })
    }
    fn now(&self) -> std::time::Instant {
        self.start + self.elapsed
    }
    fn sleep(&mut self, duration: Duration) {
        self.elapsed += duration;
    }
}

#[test]
fn a_manifest_update_that_fails_its_health_check_keeps_the_previous_binary_for_its_own_manifest_pin()
 {
    let b = Box_::new();
    fs::create_dir_all(&b.node.state).unwrap();
    let fake = Fake::default();
    let pinned = |version: &str| {
        let body = format!("{version} binary");
        let (bytes, sha) = tarball(&body);
        *fake.tarball.borrow_mut() = Some(bytes);
        manifest_tool(
            version,
            &sha,
            COMPONENTS[0],
            &tarball::host_platform(),
            Some(&sha256_of(&body)),
        )
    };
    let staged = prepare(&fake, &b.node, &b.exe(), &pinned("v2"), no_check).unwrap();
    assert!(matches!(staged, Staged::Ready { ref previous, .. } if previous == "v1"));

    let mut host = FirstFailureHost::new(&b);
    let record = swap::run(&plan_for(&b, "v2"), &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::RolledBack);
    assert_eq!(host.restarts, ["v2", "v1"]);
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));

    // The rollback's own manifest pin finds the previous binary in place.
    let rolled_back = prepare(&fake, &b.node, &b.exe(), &pinned("v1"), no_check);
    assert_eq!(
        rolled_back,
        Ok(Staged::Unchanged {
            version: "v1".into()
        })
    );
    assert_eq!(fs::read_to_string(b.exe()).unwrap(), "v1 binary");
}

/// A fake macOS launchd host for fixed-path (`live`) and legacy version-path swap tests.
struct FixedLiveHost {
    root: PathBuf,
    start: std::time::Instant,
    elapsed: Duration,
    pid: u32,
    running: Option<runtime::RunningBinary>,
    running_exe: Option<PathBuf>,
    running_sha256: Option<String>,
    /// Versions whose binary starts and publishes heartbeats cleanly.
    good: Vec<String>,
    /// If true, `live` activation starts fail (simulating a broken fixed-path boot).
    live_boot_fails: bool,
    /// If set, overrides the executable path reported by `proc_pidpath` on restart.
    override_exe: Option<PathBuf>,
    /// If set, overrides the digest reported in `Health.sha256`.
    override_health_sha256: Option<String>,
    /// If set, overrides the executable path reported in `Health.exe`.
    override_health_exe: Option<PathBuf>,
    /// If true, `restart` fails to replace the running PID.
    pid_stays_same: bool,
    /// Versions whose fixed-path signature verification passes.
    signed_versions: Vec<String>,
    running_exes: Vec<PathBuf>,
    restarts: Vec<String>,
    launch_prepares: Vec<String>,
    launch_rollbacks: Vec<String>,
}

impl FixedLiveHost {
    fn new(root: &Path, initial: runtime::RunningBinary, good: &[&str], signed: &[&str]) -> Self {
        let initial_exe = match &initial {
            runtime::RunningBinary::Live { .. } => runtime::live_agent(root),
            runtime::RunningBinary::Versioned { version } => runtime::agent(root, version),
        };
        let initial_sha = runtime::sha256_file(&initial_exe).ok();
        Self {
            root: root.to_path_buf(),
            start: std::time::Instant::now(),
            elapsed: Duration::ZERO,
            pid: 200,
            running: Some(initial),
            running_exe: Some(initial_exe),
            running_sha256: initial_sha,
            good: good.iter().map(|s| (*s).to_owned()).collect(),
            live_boot_fails: false,
            override_exe: None,
            override_health_sha256: None,
            override_health_exe: None,
            pid_stays_same: false,
            signed_versions: signed.iter().map(|s| (*s).to_owned()).collect(),
            running_exes: Vec::new(),
            restarts: Vec::new(),
            launch_prepares: Vec::new(),
            launch_rollbacks: Vec::new(),
        }
    }
}

impl swap::Host for FixedLiveHost {
    fn restart(&mut self, _unit: &str) -> bool {
        let current = runtime::current(&self.root).unwrap().unwrap();
        self.restarts.push(current.clone());
        if !self.pid_stays_same {
            self.pid += 1;
        }
        let target = self.root.join("current").join(runtime::AGENT);
        let resolved = runtime::inspect_running(&self.root, &target);
        let healthy = match &resolved {
            Some(runtime::RunningBinary::Live { version }) => {
                !self.live_boot_fails && self.good.contains(version)
            }
            Some(runtime::RunningBinary::Versioned { version }) => self.good.contains(version),
            None => false,
        };
        if healthy {
            let exe = fs::canonicalize(&target).unwrap_or(target);
            self.running_sha256 = runtime::sha256_file(&exe).ok();
            self.running_exe = Some(exe);
            self.running = resolved;
        } else {
            self.running = None;
            self.running_exe = None;
            self.running_sha256 = None;
        }
        true
    }

    fn main_pid(&mut self, _unit: &str) -> Option<u32> {
        if self.running.is_none() {
            self.pid += 1;
        }
        Some(self.pid)
    }

    fn active(&mut self, _unit: &str) -> bool {
        self.running.is_some()
    }

    fn exe(&mut self, _pid: u32) -> Option<PathBuf> {
        self.override_exe
            .clone()
            .or_else(|| self.running_exe.clone())
    }

    fn health(&mut self) -> Option<Health> {
        let running = self.running.as_ref()?;
        Some(Health {
            pid: self.pid,
            runtime_version: Some(running.version().to_owned()),
            sent_at: Utc::now(),
            sha256: self
                .override_health_sha256
                .clone()
                .or_else(|| self.running_sha256.clone()),
            exe: self
                .override_health_exe
                .clone()
                .or_else(|| self.running_exe.clone()),
        })
    }

    fn running_exes(&mut self) -> io::Result<Vec<PathBuf>> {
        let mut exes = self.running_exes.clone();
        if let Some(exe) = &self.running_exe {
            exes.push(exe.clone());
        }
        Ok(exes)
    }

    fn verify_fixed_binary(&mut self, binary: &Path) -> Result<(), ToolError> {
        let body = fs::read_to_string(binary).unwrap_or_default();
        if self.signed_versions.iter().any(|tag| body.contains(tag)) {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        } else {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                |_| {
                    macos_signature::test_support::fail(
                        3,
                        "test-requirement: code failed to satisfy specified code requirement(s)",
                    )
                },
            )
        }
    }

    fn verify_fixed_app_bundle(&mut self, app_dir: &Path) -> Result<(), ToolError> {
        let exe = app_dir.join("Contents/MacOS/orbit-agent");
        let body = fs::read_to_string(&exe).unwrap_or_default();
        if self.signed_versions.iter().any(|tag| body.contains(tag)) {
            macos_signature::verify_app_bundle_with(
                app_dir,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_app_bundle_runner(app_dir, ""),
            )
        } else {
            macos_signature::verify_app_bundle_with(
                app_dir,
                macos_signature::test_support::TEST_TEAM_ID,
                |_| {
                    macos_signature::test_support::fail(
                        3,
                        "test-requirement: code failed to satisfy specified code requirement(s)",
                    )
                },
            )
        }
    }

    fn prepare_launch_environment(&mut self, root: &Path, unit: &str) -> Result<(), ToolError> {
        if runtime::live_has_app_bundle(root) {
            self.launch_prepares.push(unit.to_owned());
        }
        Ok(())
    }

    fn rollback_launch_environment(&mut self, unit: &str) -> Result<(), ToolError> {
        self.launch_rollbacks.push(unit.to_owned());
        Ok(())
    }

    fn now(&self) -> std::time::Instant {
        self.start + self.elapsed
    }

    fn sleep(&mut self, duration: Duration) {
        self.elapsed += duration;
    }
}

fn plan_from_staged(node: &Node, version: &str, staged: Staged) -> swap::Plan {
    let Staged::Ready {
        previous,
        previous_mode,
        target_mode,
        target_binary_sha256,
        previous_binary_sha256,
        recovery_version,
    } = staged
    else {
        panic!("expected Staged::Ready, got {staged:?}");
    };
    swap::Plan {
        id: Uuid::new_v4(),
        root: node.runtime.clone(),
        version: version.into(),
        previous,
        unit: node.unit.clone(),
        state: node.state.clone(),
        target_mode,
        previous_mode,
        target_binary_sha256: Some(target_binary_sha256),
        previous_binary_sha256,
        recovery_version,
    }
}

fn seed_post_step1_mac_node() -> (Box_, Vec<u8>, String) {
    let b = Box_::new();
    fs::create_dir_all(&b.node.state).unwrap();
    // Pre-migration ad-hoc version 112da45a remains on disk alongside newly landed signed S1.
    let legacy_src = b.root().join(".112da45a");
    fs::write(&legacy_src, "legacy adhoc 112da45a").unwrap();
    runtime::build(b.root(), "112da45a", &legacy_src, &[]).unwrap();

    let (s1_bytes, s1_tar_sha) = tarball("signed S1 binary");
    let s1_src = b.root().join(".S1");
    fs::write(&s1_src, "signed S1 binary").unwrap();
    runtime::build(
        b.root(),
        "S1",
        &s1_src,
        &[(VERSION_MARKER, "S1"), (SHA256_MARKER, &s1_tar_sha)],
    )
    .unwrap();
    // Old 112da45a helper flipped `current -> S1` and recorded `previous: "112da45a"`.
    runtime::flip(b.root(), "S1").unwrap();
    let _ = fs::remove_dir_all(b.root().join("v1"));
    write_json(
        &record_path(&b.node.state),
        &InstallRecord {
            id: Uuid::new_v4(),
            version: "S1".into(),
            previous: "112da45a".into(),
            outcome: InstallOutcome::Installed,
            error: None,
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        },
    )
    .unwrap();
    (b, s1_bytes, s1_tar_sha)
}

#[test]
fn macos_fixed_path_two_step_migration_preserves_pre_migration_recovery_and_is_idempotent() {
    let (b, s1_bytes, s1_tar_sha) = seed_post_step1_mac_node();
    let s1_exe = runtime::agent(b.root(), "S1");
    assert!(
        runtime::awaiting_fixed_path(b.root(), &s1_exe),
        "transient signed agent at version path must defer brew privacy work"
    );

    // Step 2: second same-SHA same-signed-pin tool.update activates the verified fixed path.
    let fake = Fake::default();
    *fake.tarball.borrow_mut() = Some(s1_bytes);
    let staged = prepare_with_mode(
        &fake,
        &b.node,
        &s1_exe,
        &tool("S1", &s1_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap();
    assert!(matches!(
        &staged,
        Staged::Ready {
            previous,
            previous_mode: runtime::ActivationMode::Versioned,
            target_mode: runtime::ActivationMode::FixedLive,
            recovery_version: Some(recovery),
            ..
        } if previous == "S1" && recovery == "112da45a"
    ));

    let plan = plan_from_staged(&b.node, "S1", staged);
    let mut host = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Versioned {
            version: "S1".into(),
        },
        &["S1"],
        &["signed S1"],
    );
    let record = swap::run(&plan, &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::Installed, "{record:?}");
    assert_eq!(
        runtime::current(b.root()).unwrap().as_deref(),
        Some(runtime::LIVE)
    );
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S1"));
    assert!(
        b.root().join("112da45a").is_dir(),
        "pre-migration recovery version must stay"
    );
    assert!(
        b.root().join("S1").is_dir(),
        "immutable S1 version copy must stay"
    );
    assert!(runtime::live_dir(b.root()).is_dir());
    assert!(
        !runtime::awaiting_fixed_path(b.root(), &runtime::live_agent(b.root())),
        "fixed-path agent must resume normal brew observation"
    );

    // Step 3: repeating the same pin while running from `/opt/orbit-agent/live/bin/orbit-agent` is
    // idempotent and downloads nothing.
    *fake.downloads.borrow_mut() = 0;
    let repeat = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &tool("S1", &s1_tar_sha),
        runtime::ActivationMode::FixedLive,
        |_| panic!("idempotent unchanged check must not re-verify or download"),
    );
    assert_eq!(
        repeat,
        Ok(Staged::Unchanged {
            version: "S1".into()
        })
    );
    assert_eq!(*fake.downloads.borrow(), 0);
}

#[test]
fn macos_fixed_path_migration_step2_failure_rolls_back_to_version_path() {
    let (b, s1_bytes, s1_tar_sha) = seed_post_step1_mac_node();
    let s1_exe = runtime::agent(b.root(), "S1");
    let fake = Fake::default();
    *fake.tarball.borrow_mut() = Some(s1_bytes);
    let staged = prepare_with_mode(
        &fake,
        &b.node,
        &s1_exe,
        &tool("S1", &s1_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap();
    let plan = plan_from_staged(&b.node, "S1", staged);
    let mut host = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Versioned {
            version: "S1".into(),
        },
        &["S1"],
        &["signed S1"],
    );
    host.live_boot_fails = true;

    let record = swap::run(&plan, &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::RolledBack, "{record:?}");
    assert_eq!(
        record.error_code.as_deref(),
        Some("tool.agent_health_check_failed")
    );
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("S1"));
    assert_eq!(host.restarts, ["live", "S1"]);
    assert!(b.root().join("112da45a").is_dir());
    assert!(b.root().join("S1").is_dir());
}

#[test]
fn macos_fixed_path_second_real_version_swap_replaces_inode_and_prunes_safely() {
    use std::io::Read as _;
    use std::os::unix::fs::MetadataExt as _;

    let (b, s1_bytes, s1_tar_sha) = seed_post_step1_mac_node();
    // Seed an extra version still used by another process, and complete Step 2 onto S1 in live.
    let v0_src = b.root().join(".v0-running");
    fs::write(&v0_src, "running helper").unwrap();
    runtime::build(b.root(), "v0-running", &v0_src, &[]).unwrap();

    let fake = Fake::default();
    *fake.tarball.borrow_mut() = Some(s1_bytes);
    let step2 = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::agent(b.root(), "S1"),
        &tool("S1", &s1_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap();
    let mut host = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Versioned {
            version: "S1".into(),
        },
        &["S1", "S2"],
        &["signed S1", "signed S2"],
    );
    assert_eq!(
        swap::run(&plan_from_staged(&b.node, "S1", step2), &mut host)
            .unwrap()
            .outcome,
        InstallOutcome::Installed
    );

    // Hold open an fd to live/bin/orbit-agent before upgrading S1 -> S2 to prove no in-place write.
    let mut old_fd = fs::File::open(runtime::live_agent(b.root())).unwrap();
    let old_ino = old_fd.metadata().unwrap().ino();

    let (s2_bytes, s2_tar_sha) = tarball("signed S2 binary");
    *fake.tarball.borrow_mut() = Some(s2_bytes);
    let staged_s2 = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &tool("S2", &s2_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap();
    // Preparing S2 must not touch live or current before swap starts.
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S1"));

    host.running_exes
        .push(runtime::agent(b.root(), "v0-running"));
    let record = swap::run(&plan_from_staged(&b.node, "S2", staged_s2), &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::Installed, "{record:?}");
    assert_eq!(
        runtime::current(b.root()).unwrap().as_deref(),
        Some(runtime::LIVE)
    );
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S2"));
    assert_eq!(
        runtime::live_marker(b.root(), SHA256_MARKER).as_deref(),
        Some(s2_tar_sha.as_str())
    );
    let new_ino = fs::symlink_metadata(runtime::live_agent(b.root()))
        .unwrap()
        .ino();
    assert_ne!(old_ino, new_ino, "live binary must be replaced via rename");
    let mut old_content = String::new();
    old_fd.read_to_string(&mut old_content).unwrap();
    assert_eq!(old_content, "signed S1 binary");
    assert!(runtime::live_dir(b.root()).is_dir());
    assert!(b.root().join("S2").is_dir(), "active S2 kept");
    assert!(b.root().join("S1").is_dir(), "previous rollback S1 kept");
    assert!(b.root().join("v0-running").is_dir(), "running exe kept");
    assert!(
        !b.root().join("112da45a").exists(),
        "superseded unused pre-migration version pruned after S2 succeeded"
    );
}

#[test]
fn macos_fixed_path_failure_rolls_back_to_live_previous_and_blocks_unsigned_downgrade() {
    let (b, s1_bytes, s1_tar_sha) = seed_post_step1_mac_node();
    let fake = Fake::default();
    *fake.tarball.borrow_mut() = Some(s1_bytes);
    let step2 = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::agent(b.root(), "S1"),
        &tool("S1", &s1_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap();
    let mut host = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Versioned {
            version: "S1".into(),
        },
        &["S1"],
        &["signed S1", "signed S2"],
    );
    assert_eq!(
        swap::run(&plan_from_staged(&b.node, "S1", step2), &mut host)
            .unwrap()
            .outcome,
        InstallOutcome::Installed
    );

    // S2 fails health check -> rollback restores S1 inside `/opt/orbit-agent/live/bin/orbit-agent`.
    let (s2_bytes, s2_tar_sha) = tarball("signed S2 binary");
    *fake.tarball.borrow_mut() = Some(s2_bytes);
    let staged_s2 = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &tool("S2", &s2_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap();
    let record = swap::run(&plan_from_staged(&b.node, "S2", staged_s2), &mut host).unwrap();
    assert_eq!(record.outcome, InstallOutcome::RolledBack, "{record:?}");
    assert_eq!(
        runtime::current(b.root()).unwrap().as_deref(),
        Some(runtime::LIVE)
    );
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S1"));
    assert_eq!(
        fs::read_to_string(runtime::live_agent(b.root())).unwrap(),
        "signed S1 binary"
    );
    assert!(
        b.root().join("112da45a").is_dir(),
        "rollback must not prune"
    );

    // Unsigned downgrade is refused both during prepare and if directly attempted by swap.
    let (unsigned_bytes, unsigned_sha) = tarball("unsigned downgrade");
    *fake.tarball.borrow_mut() = Some(unsigned_bytes);
    let err = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &tool("v0-unsigned", &unsigned_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                |_| macos_signature::test_support::fail(3, "unsigned"),
            )
        },
    )
    .unwrap_err();
    assert_eq!(err.code, macos_signature::SIGNATURE_INVALID);

    let bad_plan = swap::Plan {
        id: Uuid::new_v4(),
        root: b.root().to_path_buf(),
        version: "112da45a".into(),
        previous: "S1".into(),
        unit: b.node.unit.clone(),
        state: b.node.state.clone(),
        target_mode: runtime::ActivationMode::FixedLive,
        previous_mode: runtime::ActivationMode::FixedLive,
        target_binary_sha256: runtime::sha256_file(&runtime::agent(b.root(), "112da45a")).ok(),
        previous_binary_sha256: runtime::sha256_file(&runtime::agent(b.root(), "S1")).ok(),
        recovery_version: None,
    };
    let bad_swap = swap::run(&bad_plan, &mut host).unwrap();
    assert_eq!(bad_swap.outcome, InstallOutcome::RolledBack);
    assert_eq!(
        bad_swap.error_code.as_deref(),
        Some(macos_signature::SIGNATURE_INVALID)
    );
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S1"));
}

#[test]
fn macos_fixed_path_restart_and_interruption_recovery() {
    let (b, _, s1_tar_sha) = seed_post_step1_mac_node();
    let s1_exe = runtime::agent(b.root(), "S1");

    // 1. Interrupted Step 2 (S1 -> S1) that rebooted before `current -> live` must settle
    //    `RolledBack`, never `Installed`.
    write_json(
        &record_path(&b.node.state),
        &InstallRecord {
            id: Uuid::new_v4(),
            version: "S1".into(),
            previous: "S1".into(),
            outcome: InstallOutcome::Swapping,
            error: None,
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        },
    )
    .unwrap();
    let settled = recover_with_mode(
        &b.node,
        Some(&s1_exe),
        runtime::ActivationMode::FixedLive,
        |_| Ok(()),
        || false,
    )
    .unwrap();
    assert_eq!(settled.outcome, InstallOutcome::RolledBack);
    assert_eq!(settled.error_code.as_deref(), Some(INTERRUPTED));
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("S1"));

    // 2. Activate S1 into live and verify normal restart resolves `RunningBinary::Live { S1 }`.
    runtime::activate_live(b.root(), "S1", None, |_| Ok(())).unwrap();
    assert_eq!(
        runtime::inspect_running(b.root(), &b.root().join("current").join(runtime::AGENT)),
        Some(runtime::RunningBinary::Live {
            version: "S1".into()
        })
    );

    // 3. Interrupted S1 -> S2 where power failed right after renaming live/bin/orbit-agent to S2
    //    and before updating live/.orbit-version: recovery reconciles markers and settles Installed.
    let s2_src = b.root().join(".S2");
    fs::write(&s2_src, "signed S2 binary").unwrap();
    runtime::build(
        b.root(),
        "S2",
        &s2_src,
        &[(VERSION_MARKER, "S2"), (SHA256_MARKER, &"2".repeat(64))],
    )
    .unwrap();
    let staged_s2 = runtime::live_dir(b.root()).join("bin/.orbit-agent.crash.stage");
    fs::write(&staged_s2, "signed S2 binary").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&staged_s2, fs::Permissions::from_mode(0o755)).unwrap();
    fs::rename(&staged_s2, runtime::live_agent(b.root())).unwrap();
    // Marker still lags at S1 while binary on disk is S2.
    assert_eq!(
        runtime::live_marker(b.root(), VERSION_MARKER).as_deref(),
        Some("S1")
    );
    write_json(
        &record_path(&b.node.state),
        &InstallRecord {
            id: Uuid::new_v4(),
            version: "S2".into(),
            previous: "S1".into(),
            outcome: InstallOutcome::Swapping,
            error: None,
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        },
    )
    .unwrap();
    let recovered = recover_with_mode(
        &b.node,
        Some(&runtime::live_agent(b.root())),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
        || false,
    )
    .unwrap();
    assert_eq!(recovered.outcome, InstallOutcome::Installed);
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S2"));
    assert_eq!(
        runtime::live_marker(b.root(), SHA256_MARKER).as_deref(),
        Some("2".repeat(64).as_str())
    );

    // 4. Interrupted S2 -> S3 where live was never updated (reboots still on S2) settles RolledBack.
    let _ = s1_tar_sha;
    write_json(
        &record_path(&b.node.state),
        &InstallRecord {
            id: Uuid::new_v4(),
            version: "S3".into(),
            previous: "S2".into(),
            outcome: InstallOutcome::Swapping,
            error: None,
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        },
    )
    .unwrap();
    let rolled = recover_with_mode(
        &b.node,
        Some(&runtime::live_agent(b.root())),
        runtime::ActivationMode::FixedLive,
        |_| Ok(()),
        || false,
    )
    .unwrap();
    assert_eq!(rolled.outcome, InstallOutcome::RolledBack);
    assert_eq!(rolled.error_code.as_deref(), Some(INTERRUPTED));
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S2"));
}

#[test]
fn macos_fixed_path_rejects_wrong_signed_digest_wrong_path_and_reserved_aliases() {
    let (b, _, s1_tar_sha) = seed_post_step1_mac_node();
    let s1_exe = runtime::agent(b.root(), "S1");
    let fake = Fake::default();

    // 1. Wrong signed binary digest on disk vs pinned tarball is refused before swap.
    let (other_s1_bytes, other_s1_tar_sha) = tarball("different signed S1 bytes");
    fs::write(
        b.root().join("S1/.orbit-sha256"),
        format!("{other_s1_tar_sha}\n"),
    )
    .unwrap();
    *fake.tarball.borrow_mut() = Some(other_s1_bytes);
    let err = prepare_with_mode(
        &fake,
        &b.node,
        &s1_exe,
        &tool("S1", &other_s1_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_version_conflict");

    // Restore S1 marker and activate S1 into live cleanly.
    fs::write(b.root().join("S1/.orbit-sha256"), format!("{s1_tar_sha}\n")).unwrap();
    runtime::activate_live(b.root(), "S1", None, |_| Ok(())).unwrap();

    // 2. Reserved names and symlink aliases to `live` are refused before downloading.
    for reserved in ["live", "LIVE", "Live", "current", "CURRENT"] {
        let err = prepare_with_mode(
            &fake,
            &b.node,
            &runtime::live_agent(b.root()),
            &tool(reserved, &"a".repeat(64)),
            runtime::ActivationMode::FixedLive,
            no_check,
        )
        .unwrap_err();
        assert_eq!(err.code, "tool.release_invalid", "{reserved}");
    }
    std::os::unix::fs::symlink(runtime::LIVE, b.root().join("live-alias")).unwrap();
    let err = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &tool("live-alias", &"a".repeat(64)),
        runtime::ActivationMode::FixedLive,
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_version_conflict");

    // 3. Stage S2 cleanly, then verify swap rejects wrong running path, wrong health digest, or
    //    unchanged PID across restart and rolls back cleanly to S1 in live.
    let (s2_bytes, s2_tar_sha) = tarball("signed S2 binary");
    *fake.tarball.borrow_mut() = Some(s2_bytes);
    let staged = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &tool("S2", &s2_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
    )
    .unwrap();
    let plan = plan_from_staged(&b.node, "S2", staged);

    // 3a. Wrong running executable path (reports version folder instead of `/live/bin/orbit-agent`).
    let mut wrong_path = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Live {
            version: "S1".into(),
        },
        &["S1", "S2"],
        &["signed S1", "signed S2"],
    );
    wrong_path.override_exe = Some(runtime::agent(b.root(), "S2"));
    let res = swap::run(&plan, &mut wrong_path).unwrap();
    assert_ne!(res.outcome, InstallOutcome::Installed);
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S1"));

    // 3b. Wrong binary digest reported in Health.sha256.
    let mut wrong_digest = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Live {
            version: "S1".into(),
        },
        &["S1", "S2"],
        &["signed S1", "signed S2"],
    );
    wrong_digest.override_health_sha256 = Some("f".repeat(64));
    let res = swap::run(&plan, &mut wrong_digest).unwrap();
    assert_ne!(res.outcome, InstallOutcome::Installed);
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S1"));

    // 3c. PID does not change on restart (old binary still in memory).
    let mut same_pid = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Live {
            version: "S1".into(),
        },
        &["S1", "S2"],
        &["signed S1", "signed S2"],
    );
    same_pid.pid_stays_same = true;
    let res = swap::run(&plan, &mut same_pid).unwrap();
    assert_ne!(res.outcome, InstallOutcome::Installed);
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("S1"));
}

#[test]
fn linux_versioned_mode_preserved_and_never_uses_live() {
    let b = Box_::new();
    let fake = Fake::default();
    let (v2_bytes, v2_sha) = tarball("linux v2 binary");
    *fake.tarball.borrow_mut() = Some(v2_bytes);
    let staged = prepare_with_mode(
        &fake,
        &b.node,
        &b.exe(),
        &tool("v2", &v2_sha),
        runtime::ActivationMode::Versioned,
        no_check,
    )
    .unwrap();
    assert!(matches!(
        &staged,
        Staged::Ready {
            previous,
            previous_mode: runtime::ActivationMode::Versioned,
            target_mode: runtime::ActivationMode::Versioned,
            ..
        } if previous == "v1"
    ));
    assert!(!runtime::live_dir(b.root()).exists());

    // Versioned mode (Linux) refuses an agent running from `live`.
    runtime::activate_live(b.root(), "v1", None, |_| Ok(())).unwrap();
    let err = prepare_with_mode(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &tool("v2", &v2_sha),
        runtime::ActivationMode::Versioned,
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_not_in_runtime");
}

fn app_bundle_plist() -> &'static str {
    r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.orbit.agent</string>
  <key>CFBundleExecutable</key><string>orbit-agent</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleName</key><string>Orbit Agent</string>
  <key>CFBundleDisplayName</key><string>Orbit Agent</string>
  <key>CFBundleIconFile</key><string>Orbit</string>
  <key>OrbitAgentCommit</key><string>0123456789abcdef0123456789abcdef01234567</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
"#
}

fn build_zip_bytes(entries: &[(&str, u32, &[u8])]) -> (Vec<u8>, String) {
    use std::io::Write as _;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut writer = ::zip::ZipWriter::new(&mut buf);
        for &(name, mode, data) in entries {
            let options = ::zip::write::SimpleFileOptions::default()
                .compression_method(::zip::CompressionMethod::Deflated)
                .unix_permissions(mode);
            if name.ends_with('/') {
                writer.add_directory(name, options).unwrap();
            } else {
                writer.start_file(name, options).unwrap();
                writer.write_all(data).unwrap();
            }
        }
        writer.finish().unwrap();
    }
    let bytes = buf.into_inner();
    use sha2::Digest as _;
    let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
    (bytes, sha)
}

fn orbit_agent_app_zip(body: &str) -> (Vec<u8>, String) {
    build_zip_bytes(&[
        ("Orbit Agent.app/", 0o040_755, b""),
        ("Orbit Agent.app/Contents/", 0o040_755, b""),
        ("Orbit Agent.app/Contents/MacOS/", 0o040_755, b""),
        ("Orbit Agent.app/Contents/Resources/", 0o040_755, b""),
        ("Orbit Agent.app/Contents/_CodeSignature/", 0o040_755, b""),
        (
            "Orbit Agent.app/Contents/Info.plist",
            0o100_644,
            app_bundle_plist().as_bytes(),
        ),
        (
            "Orbit Agent.app/Contents/MacOS/orbit-agent",
            0o100_755,
            body.as_bytes(),
        ),
        (
            "Orbit Agent.app/Contents/Resources/Orbit.icns",
            0o100_644,
            b"icns-orbit-icon-bytes",
        ),
        (
            "Orbit Agent.app/Contents/_CodeSignature/CodeResources",
            0o100_644,
            b"<plist version=\"1.0\"><dict/></plist>\n",
        ),
    ])
}

fn app_bundle_tool(version: &str, sha: &str) -> ToolInput {
    serde_json::from_value(json!({
        "manager": "agent", "package": "orbit-agent", "desired_version": version, "package_owned": true,
        "release": {
            "url": "https://github.com/hardimpactdev/orbit/releases/download/x/Orbit-Agent.app.zip",
            "sha256": sha,
            "source": runtime::APP_BUNDLE_AGENT,
        },
    }))
    .unwrap()
}

#[test]
fn orbit_agent_app_zip_migration_upgrade_and_rollback_to_bare_work_end_to_end() {
    let (b, s1_bytes, s1_tar_sha) = seed_post_step1_mac_node();
    let fake = Fake::default();

    // Activate legacy bare S1 into fixed live path first (simulating current nick/mini state).
    *fake.tarball.borrow_mut() = Some(s1_bytes);
    let step2 = prepare_with_verifiers(
        &fake,
        &b.node,
        &runtime::agent(b.root(), "S1"),
        &tool("S1", &s1_tar_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
        |_| panic!("bare tarball must not invoke app bundle verifier"),
    )
    .unwrap();
    let mut host = FixedLiveHost::new(
        b.root(),
        runtime::RunningBinary::Versioned {
            version: "S1".into(),
        },
        &["S1", "B1", "B2"],
        &["signed S1", "signed B1", "signed B2"],
    );
    assert_eq!(
        swap::run(&plan_from_staged(&b.node, "S1", step2), &mut host)
            .unwrap()
            .outcome,
        InstallOutcome::Installed
    );
    assert!(!runtime::live_has_app_bundle(b.root()));
    assert!(host.launch_prepares.is_empty());

    // 1. Upgrade bare S1 -> Orbit Agent.app B1 (.zip).
    let (b1_zip, b1_zip_sha) = orbit_agent_app_zip("signed B1 app binary");
    *fake.tarball.borrow_mut() = Some(b1_zip);
    let staged_b1 = prepare_with_verifiers(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &app_bundle_tool("B1", &b1_zip_sha),
        runtime::ActivationMode::FixedLive,
        |_| panic!("app bundle zip must not invoke bare binary verifier"),
        |app_dir| {
            macos_signature::verify_app_bundle_with(
                app_dir,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_app_bundle_runner(app_dir, ""),
            )
        },
    )
    .unwrap();
    // Compat symlink created in <root>/B1/bin/orbit-agent.
    assert_eq!(
        fs::read_link(runtime::agent(b.root(), "B1")).unwrap(),
        Path::new(runtime::COMPAT_BIN_SYMLINK_TARGET)
    );
    assert_eq!(
        fs::read_to_string(runtime::agent(b.root(), "B1")).unwrap(),
        "signed B1 app binary"
    );

    let record_b1 = swap::run(&plan_from_staged(&b.node, "B1", staged_b1), &mut host).unwrap();
    assert_eq!(
        record_b1.outcome,
        InstallOutcome::Installed,
        "{record_b1:?}"
    );
    assert!(runtime::live_has_app_bundle(b.root()));
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("B1"));
    assert_eq!(host.launch_prepares, [b.node.unit.as_str()]);
    assert!(host.launch_rollbacks.is_empty());
    assert_eq!(
        fs::read_link(runtime::live_agent(b.root())).unwrap(),
        Path::new(runtime::COMPAT_BIN_SYMLINK_TARGET)
    );
    assert_eq!(
        runtime::inspect_running(b.root(), &runtime::live_app_bundle_agent(b.root())),
        Some(runtime::RunningBinary::Live {
            version: "B1".into()
        })
    );

    // 2. Upgrade Orbit Agent.app B1 -> Orbit Agent.app B2 (.zip) while running from bundle exe.
    let (b2_zip, b2_zip_sha) = orbit_agent_app_zip("signed B2 app binary");
    *fake.tarball.borrow_mut() = Some(b2_zip);
    let staged_b2 = prepare_with_verifiers(
        &fake,
        &b.node,
        &runtime::live_app_bundle_agent(b.root()),
        &app_bundle_tool("B2", &b2_zip_sha),
        runtime::ActivationMode::FixedLive,
        |_| panic!("app bundle zip must not invoke bare binary verifier"),
        |app_dir| {
            macos_signature::verify_app_bundle_with(
                app_dir,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_app_bundle_runner(app_dir, ""),
            )
        },
    )
    .unwrap();
    let record_b2 = swap::run(&plan_from_staged(&b.node, "B2", staged_b2), &mut host).unwrap();
    assert_eq!(
        record_b2.outcome,
        InstallOutcome::Installed,
        "{record_b2:?}"
    );
    assert_eq!(runtime::live_version(b.root()).as_deref(), Some("B2"));
    assert_eq!(
        fs::read_to_string(runtime::live_app_bundle_agent(b.root())).unwrap(),
        "signed B2 app binary"
    );

    // 3. Rollback test: bare S1 -> failing Orbit Agent.app B3 restores bare S1 + rolls back launch env.
    let (b_rb, s1_rb_bytes, s1_rb_sha) = seed_post_step1_mac_node();
    let fake_rb = Fake::default();
    *fake_rb.tarball.borrow_mut() = Some(s1_rb_bytes);
    let s1_step = prepare_with_verifiers(
        &fake_rb,
        &b_rb.node,
        &runtime::agent(b_rb.root(), "S1"),
        &tool("S1", &s1_rb_sha),
        runtime::ActivationMode::FixedLive,
        |binary| {
            macos_signature::verify_binary_with(
                binary,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_runner(binary, ""),
            )
        },
        |_| panic!("unexpected bundle verifier"),
    )
    .unwrap();
    let mut host_rb = FixedLiveHost::new(
        b_rb.root(),
        runtime::RunningBinary::Versioned {
            version: "S1".into(),
        },
        &["S1"], // B3 is NOT in `good`, so health check fails!
        &["signed S1", "signed B3"],
    );
    assert_eq!(
        swap::run(&plan_from_staged(&b_rb.node, "S1", s1_step), &mut host_rb)
            .unwrap()
            .outcome,
        InstallOutcome::Installed
    );

    let (b3_zip, b3_zip_sha) = orbit_agent_app_zip("signed B3 failing app binary");
    *fake_rb.tarball.borrow_mut() = Some(b3_zip);
    let staged_b3 = prepare_with_verifiers(
        &fake_rb,
        &b_rb.node,
        &runtime::live_agent(b_rb.root()),
        &app_bundle_tool("B3", &b3_zip_sha),
        runtime::ActivationMode::FixedLive,
        |_| panic!("unexpected bare verifier"),
        |app_dir| {
            macos_signature::verify_app_bundle_with(
                app_dir,
                macos_signature::test_support::TEST_TEAM_ID,
                macos_signature::test_support::valid_app_bundle_runner(app_dir, ""),
            )
        },
    )
    .unwrap();
    let rb_record =
        swap::run(&plan_from_staged(&b_rb.node, "B3", staged_b3), &mut host_rb).unwrap();
    assert_eq!(
        rb_record.outcome,
        InstallOutcome::RolledBack,
        "{rb_record:?}"
    );
    assert_eq!(runtime::live_version(b_rb.root()).as_deref(), Some("S1"));
    assert!(
        !runtime::live_has_app_bundle(b_rb.root()),
        "rollback to bare S1 must remove live/Orbit Agent.app"
    );
    assert!(
        !fs::symlink_metadata(runtime::live_agent(b_rb.root()))
            .unwrap()
            .file_type()
            .is_symlink(),
        "rollback to bare S1 must restore regular live/bin/orbit-agent"
    );
    assert_eq!(host_rb.launch_prepares, [b_rb.node.unit.as_str()]);
    assert_eq!(host_rb.launch_rollbacks, [b_rb.node.unit.as_str()]);
}

#[test]
fn hardened_app_bundle_zip_rejects_traversal_symlinks_outside_root_and_missing_icon() {
    let b = Box_::new();
    runtime::activate_live(b.root(), "v1", None, |_| Ok(())).unwrap();
    let fake = Fake::default();

    // 1. Path traversal entry.
    let (traversal, sha) = build_zip_bytes(&[
        (
            "Orbit Agent.app/Contents/Info.plist",
            0o100_644,
            app_bundle_plist().as_bytes(),
        ),
        ("../escape.txt", 0o100_644, b"evil"),
    ]);
    *fake.tarball.borrow_mut() = Some(traversal);
    let err = prepare_with_verifiers(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &app_bundle_tool("v2", &sha),
        runtime::ActivationMode::FixedLive,
        no_check,
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.release_layout_mismatch");

    // 2. Entry outside Orbit Agent.app/ root.
    let (outside, sha) = build_zip_bytes(&[
        (
            "Orbit Agent.app/Contents/Info.plist",
            0o100_644,
            app_bundle_plist().as_bytes(),
        ),
        ("Other.app/Contents/MacOS/orbit-agent", 0o100_755, b"bin"),
    ]);
    *fake.tarball.borrow_mut() = Some(outside);
    let err = prepare_with_verifiers(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &app_bundle_tool("v2", &sha),
        runtime::ActivationMode::FixedLive,
        no_check,
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.release_layout_mismatch");

    // 3. Symlink inside zip.
    let (symlink_zip, sha) = {
        use std::io::Write as _;
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut writer = ::zip::ZipWriter::new(&mut buf);
            let reg = ::zip::write::SimpleFileOptions::default().unix_permissions(0o644);
            let exe = ::zip::write::SimpleFileOptions::default().unix_permissions(0o755);
            writer
                .start_file("Orbit Agent.app/Contents/Info.plist", reg)
                .unwrap();
            writer.write_all(app_bundle_plist().as_bytes()).unwrap();
            writer
                .add_symlink(
                    "Orbit Agent.app/Contents/Resources/Orbit.icns",
                    "/etc/passwd",
                    reg,
                )
                .unwrap();
            writer
                .start_file("Orbit Agent.app/Contents/MacOS/orbit-agent", exe)
                .unwrap();
            writer.write_all(b"bin").unwrap();
            writer.finish().unwrap();
        }
        let bytes = buf.into_inner();
        use sha2::Digest as _;
        let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
        (bytes, sha)
    };
    *fake.tarball.borrow_mut() = Some(symlink_zip);
    let err = prepare_with_verifiers(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &app_bundle_tool("v2", &sha),
        runtime::ActivationMode::FixedLive,
        no_check,
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.release_layout_mismatch");

    // 4. Missing Orbit.icns.
    let (no_icon, sha) = build_zip_bytes(&[
        (
            "Orbit Agent.app/Contents/Info.plist",
            0o100_644,
            app_bundle_plist().as_bytes(),
        ),
        (
            "Orbit Agent.app/Contents/MacOS/orbit-agent",
            0o100_755,
            b"bin",
        ),
    ]);
    *fake.tarball.borrow_mut() = Some(no_icon);
    let err = prepare_with_verifiers(
        &fake,
        &b.node,
        &runtime::live_agent(b.root()),
        &app_bundle_tool("v2", &sha),
        runtime::ActivationMode::FixedLive,
        no_check,
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.release_layout_mismatch");

    // 5. Case-insensitive APFS path collisions (file/file, file/dir, ancestor dir).
    for (label, entries) in [
        (
            "file_file_case_collision",
            vec![
                (
                    "Orbit Agent.app/Contents/Info.plist",
                    0o100_644,
                    app_bundle_plist().as_bytes(),
                ),
                (
                    "Orbit Agent.app/Contents/info.plist",
                    0o100_644,
                    b"evil-plist".as_slice(),
                ),
                (
                    "Orbit Agent.app/Contents/MacOS/orbit-agent",
                    0o100_755,
                    b"bin".as_slice(),
                ),
                (
                    "Orbit Agent.app/Contents/Resources/Orbit.icns",
                    0o100_644,
                    b"icns".as_slice(),
                ),
            ],
        ),
        (
            "file_dir_case_collision",
            vec![
                (
                    "Orbit Agent.app/Contents/Resources/",
                    0o040_755,
                    b"".as_slice(),
                ),
                (
                    "Orbit Agent.app/Contents/resources",
                    0o100_644,
                    b"evil".as_slice(),
                ),
                (
                    "Orbit Agent.app/Contents/Info.plist",
                    0o100_644,
                    app_bundle_plist().as_bytes(),
                ),
                (
                    "Orbit Agent.app/Contents/MacOS/orbit-agent",
                    0o100_755,
                    b"bin".as_slice(),
                ),
            ],
        ),
        (
            "ancestor_dir_case_collision",
            vec![
                (
                    "Orbit Agent.app/Contents/Info.plist",
                    0o100_644,
                    app_bundle_plist().as_bytes(),
                ),
                (
                    "Orbit Agent.app/contents/Extra.txt",
                    0o100_644,
                    b"evil".as_slice(),
                ),
                (
                    "Orbit Agent.app/Contents/MacOS/orbit-agent",
                    0o100_755,
                    b"bin".as_slice(),
                ),
                (
                    "Orbit Agent.app/Contents/Resources/Orbit.icns",
                    0o100_644,
                    b"icns".as_slice(),
                ),
            ],
        ),
    ] {
        let (colliding, sha) = build_zip_bytes(&entries);
        *fake.tarball.borrow_mut() = Some(colliding);
        let err = prepare_with_verifiers(
            &fake,
            &b.node,
            &runtime::live_agent(b.root()),
            &app_bundle_tool("v2", &sha),
            runtime::ActivationMode::FixedLive,
            no_check,
            no_check,
        )
        .unwrap_err();
        assert_eq!(err.code, "tool.release_layout_mismatch", "{label}: {err}");
    }

    // 6. ZIP rejected in Linux Versioned mode.
    let (valid_zip, sha) = orbit_agent_app_zip("signed B1");
    *fake.tarball.borrow_mut() = Some(valid_zip);
    let b_linux = Box_::new();
    let err = prepare_with_verifiers(
        &fake,
        &b_linux.node,
        &b_linux.exe(),
        &app_bundle_tool("v2", &sha),
        runtime::ActivationMode::Versioned,
        no_check,
        no_check,
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.release_layout_mismatch");
}

/// `tool(version, sha)` pinned from the promoted release manifest entry `component` on `platform`, whose executable has
/// `binary_sha256`.
fn manifest_tool(
    version: &str,
    sha: &str,
    component: &str,
    platform: &str,
    binary_sha256: Option<&str>,
) -> ToolInput {
    let mut input = tool(version, sha);
    let release = input.release.as_mut().unwrap();
    release.manifest = Some(tarball::ManifestIdentity {
        component: component.into(),
        platform: platform.into(),
        binary_sha256: binary_sha256.map(str::to_owned),
    });
    input
}

fn sha256_of(body: &str) -> String {
    use sha2::Digest as _;
    format!("{:x}", sha2::Sha256::digest(body.as_bytes()))
}

#[test]
fn a_manifest_pin_of_this_hosts_agent_with_its_executable_digest_is_built_in() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let input = manifest_tool(
        "v2",
        &sha,
        COMPONENTS[0],
        &tarball::host_platform(),
        Some(&sha256_of("v2 binary")),
    );
    let staged = prepare(&fake, &b.node, &b.exe(), &input, no_check).unwrap();
    assert!(
        matches!(staged, Staged::Ready { ref target_binary_sha256, .. }
        if *target_binary_sha256 == sha256_of("v2 binary"))
    );
    assert_eq!(runtime::marker(b.root(), "v2", ".orbit-sha256"), Some(sha));
}

#[test]
fn a_manifest_pin_of_another_platform_is_refused_before_it_is_downloaded() {
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let host = tarball::host_platform();
    let other_arch = if host.ends_with("x86_64") {
        host.replace("x86_64", "arm64")
    } else {
        host.replace("arm64", "x86_64")
    };
    let other_os = if host.starts_with("linux") {
        host.replace("linux", "darwin")
    } else {
        host.replace("darwin", "linux")
    };
    for platform in [other_os, other_arch] {
        let b = Box_::new();
        let input = manifest_tool("v2", &sha, COMPONENTS[0], &platform, None);
        let err = prepare(&fake, &b.node, &b.exe(), &input, no_check).unwrap_err();
        assert_eq!(err.code, "tool.release_platform_mismatch", "{platform}");
        assert_eq!(only_entries(b.root()), ["current", "v1"]);
    }
    assert_eq!(*fake.downloads.borrow(), 0);
}

#[test]
fn a_manifest_pin_of_another_component_is_refused_before_it_is_downloaded() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    for component in ["conn-server", "unsupported-agent", "agents"] {
        let input = manifest_tool("v2", &sha, component, &tarball::host_platform(), None);
        let err = prepare(&fake, &b.node, &b.exe(), &input, no_check).unwrap_err();
        assert_eq!(err.code, "tool.release_component_mismatch", "{component}");
    }
    assert_eq!(*fake.downloads.borrow(), 0);
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
}

#[test]
fn a_manifest_pin_is_accepted_only_as_the_current_component_of_its_platform() {
    let platforms = ["linux-x86_64", "linux-aarch64", "darwin-arm64"];
    for host in platforms {
        for platform in platforms {
            let check = |component: &str| {
                let input = manifest_tool("v2", &"a".repeat(64), component, platform, None);
                let release = input.release.unwrap();
                release
                    .check_manifest(Some(COMPONENTS), host)
                    .map_err(|e| e.code)
            };
            let expected = if platform == host {
                Ok(())
            } else {
                Err("tool.release_platform_mismatch")
            };
            assert_eq!(check("agent"), expected, "{platform} on {host}");
            assert_eq!(
                check("unsupported-agent"),
                Err("tool.release_component_mismatch"),
                "{platform} on {host}"
            );
        }
    }
}

#[test]
fn an_executable_that_is_not_the_manifest_digest_is_never_built_in_or_verified() {
    let b = Box_::new();
    let fake = Fake::default();
    // The archive is the pinned one, so only the executable digest can catch it.
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let input = manifest_tool(
        "v2",
        &sha,
        COMPONENTS[0],
        &tarball::host_platform(),
        Some(&sha256_of("another v2 binary")),
    );
    let err = prepare(&fake, &b.node, &b.exe(), &input, |_: &Path| {
        panic!("the platform check runs only on the pinned executable")
    })
    .unwrap_err();
    assert_eq!(err.code, "tool.release_binary_checksum_mismatch");
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
    assert_eq!(runtime::marker(b.root(), "v2", ".orbit-sha256"), None);
}

#[test]
fn a_manifest_digest_is_not_the_archive_digest() {
    // A Hub that pins the archive digest as the executable digest is refused: the two are never the same bytes.
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let input = manifest_tool(
        "v2",
        &sha,
        COMPONENTS[0],
        &tarball::host_platform(),
        Some(&sha),
    );
    let err = prepare(&fake, &b.node, &b.exe(), &input, no_check).unwrap_err();
    assert_eq!(err.code, "tool.release_binary_checksum_mismatch");
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
}

#[test]
fn a_manifest_pin_still_runs_the_platform_signature_check() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let input = manifest_tool(
        "v2",
        &sha,
        COMPONENTS[0],
        &tarball::host_platform(),
        Some(&sha256_of("v2 binary")),
    );
    let err = prepare(&fake, &b.node, &b.exe(), &input, |_: &Path| {
        Err(ToolError::new("tool.agent_signature_invalid", "unsigned"))
    })
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_signature_invalid");
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
}

#[test]
fn a_pin_without_manifest_identity_keeps_working() {
    // Older Hubs' pins carry no `manifest`; the archive digest stays the only check.
    let input = tool("v2", &"a".repeat(64));
    assert!(input.release.as_ref().unwrap().manifest.is_none());
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha), no_check).unwrap();
    assert!(matches!(staged, Staged::Ready { .. }));
}

#[test]
fn a_malformed_manifest_identity_is_an_invalid_release() {
    for manifest in [
        json!({"component": "", "platform": "linux-x86_64"}),
        json!({"component": "agent", "platform": "Linux x86"}),
        json!({"component": "agent", "platform": "linux-x86_64", "binary_sha256": "ABC"}),
    ] {
        let input: ToolInput = serde_json::from_value(json!({
            "manager": "agent", "package": "orbit-agent", "desired_version": "v2", "package_owned": true,
            "release": {"url": "https://github.com/hardimpactdev/orbit/releases/download/x/orbit-agent.tar.gz",
                        "sha256": "a".repeat(64), "source": "orbit-agent", "manifest": manifest},
        }))
        .unwrap();
        let err = pin(&input).err().unwrap();
        assert_eq!(err.code, "tool.release_invalid", "{manifest}");
    }
}

#[test]
fn orbit_manager_dual_accepts_orbit_agent_and_echoes_manager_in_receipt() {
    let make_input = |manager: &str, package: &str, sha: &str| -> ToolInput {
        serde_json::from_value(json!({
            "manager": manager,
            "package": package,
            "desired_version": "v2",
            "package_owned": true,
            "release": {
                "url": "https://example.test/orbit-agent.tar.gz",
                "sha256": sha,
                "source": "orbit-agent",
            },
        }))
        .unwrap()
    };

    let sha_placeholder = "a".repeat(64);
    let agent_ok = make_input(MANAGER, PACKAGE, &sha_placeholder);
    let agent_wrong = make_input(MANAGER, "other-pkg", &sha_placeholder);
    let orbit_ok = make_input(ORBIT_MANAGER, PACKAGE, &sha_placeholder);
    let orbit_other = make_input(ORBIT_MANAGER, "other-pkg", &sha_placeholder);
    let apt_agent = make_input("apt", PACKAGE, &sha_placeholder);

    assert!(is_agent(&agent_ok));
    assert!(is_agent(&agent_wrong));
    assert!(is_agent(&orbit_ok));
    assert!(!is_agent(&orbit_other));
    assert!(!is_agent(&apt_agent));

    // Legacy `("agent", "other-pkg")` keeps its existing package validation error.
    let err = pin(&agent_wrong).err().unwrap();
    assert_eq!(err.code, "tool.package_invalid");

    // `("orbit", "orbit-agent")` passes pin + prepare identically to `("agent", "orbit-agent")`.
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v2 via orbit manager");
    *fake.tarball.borrow_mut() = Some(bytes);
    let orbit_input = make_input(ORBIT_MANAGER, PACKAGE, &sha);
    let staged = prepare(&fake, &b.node, &b.exe(), &orbit_input, no_check).unwrap();
    assert!(matches!(staged, Staged::Ready { .. }));

    // Receipt builder echoes the incoming manager (`"agent"` or `"orbit"`).
    let agent_receipt = write_answer(&b.node, &agent_ok, "swapping", "applied", "v1");
    assert_eq!(agent_receipt["manager"], MANAGER);
    assert_eq!(agent_receipt["package"], PACKAGE);

    let orbit_receipt = write_answer(&b.node, &orbit_input, "swapping", "applied", "v1");
    assert_eq!(orbit_receipt["manager"], ORBIT_MANAGER);
    assert_eq!(orbit_receipt["package"], PACKAGE);
}
