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
    assert_eq!(
        staged,
        Ok(Staged::Ready {
            previous: "v1".into()
        })
    );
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
        at: Utc::now(),
    };
    write_json(&record_path(&b.node.state), &record).unwrap();
    record
}

fn record_of(b: &Box_) -> InstallRecord {
    serde_json::from_slice(&fs::read(record_path(&b.node.state)).unwrap()).unwrap()
}

#[test]
fn an_interrupted_swap_whose_version_runs_is_installed_on_startup() {
    let b = Box_::new();
    let record = swapping(&b, "v1");
    let settled = recover_with(&b.node, Some("v1"), || false).unwrap();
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
        macos_signature::verify_binary_with(binary, |_| {
            macos_signature::test_support::fail(
                3,
                "test-requirement: code failed to satisfy specified code requirement(s)",
            )
        })
    })
    .unwrap_err();
    assert_eq!(err.code, macos_signature::SIGNATURE_INVALID);
    assert_eq!(only_entries(b.root()), ["current", "v1"]);
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));

    // A candidate with extra entitlements is also refused before runtime::build.
    let err = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha), |binary| {
        macos_signature::verify_binary_with(
            binary,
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
            macos_signature::test_support::valid_runner(binary, ""),
        )
    });
    assert_eq!(
        staged,
        Ok(Staged::Ready {
            previous: "v1".into()
        })
    );
    assert_eq!(only_entries(b.root()), ["current", "v1", "v2"]);
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
    assert_eq!(
        runtime::marker(b.root(), "v2", SHA256_MARKER),
        Some(sha.clone())
    );
}

#[test]
fn existing_adhoc_predecessor_stays_unchanged_and_remains_rollback_target_on_first_failure() {
    use std::time::Instant;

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
            macos_signature::test_support::valid_runner(binary, ""),
        )
    });
    assert_eq!(
        staged,
        Ok(Staged::Ready {
            previous: "v1".into()
        })
    );

    // 3. When v2 fails its health check during swap, rollback restores ad-hoc predecessor v1.
    struct FirstFailureHost {
        root: PathBuf,
        start: Instant,
        elapsed: Duration,
        pid: u32,
        running: Option<String>,
        restarts: Vec<String>,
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
            })
        }
        fn now(&self) -> Instant {
            self.start + self.elapsed
        }
        fn sleep(&mut self, duration: Duration) {
            self.elapsed += duration;
        }
    }

    let plan = plan_for(&b, "v2");
    let mut host = FirstFailureHost {
        root: b.root().to_path_buf(),
        start: Instant::now(),
        elapsed: Duration::ZERO,
        pid: 100,
        running: Some("v1".into()),
        restarts: Vec::new(),
    };
    let record = swap::run(&plan, &mut host);
    assert_eq!(record.outcome, InstallOutcome::RolledBack);
    assert_eq!(
        record.error_code.as_deref(),
        Some("tool.agent_health_check_failed")
    );
    assert_eq!(runtime::current(b.root()).unwrap().as_deref(), Some("v1"));
    assert_eq!(host.restarts, ["v2", "v1"]);
}
