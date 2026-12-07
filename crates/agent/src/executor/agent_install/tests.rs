//! The agent Tool's write against a runtime folder and a fake curl; `tar` runs for real.

use std::cell::RefCell;
use std::time::Duration;

use orbit_host::Exit;
use serde_json::json;

use super::*;

/// Serves `tarball` to curl and runs `tar`.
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

    fn exec(&self, _: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        assert_eq!(argv, ["/usr/bin/curl", "--config", "-"]);
        let config = String::from_utf8(stdin.unwrap().to_vec()).unwrap();
        // The URL reaches curl on standard input only.
        assert!(argv.iter().all(|a| !a.contains("https://")));
        *self.downloads.borrow_mut() += 1;
        let output = config
            .lines()
            .find_map(|l| l.strip_prefix("output = \""))
            .and_then(|l| l.strip_suffix('"'))
            .unwrap();
        match self.tarball.borrow().clone() {
            Some(bytes) => {
                fs::write(output, bytes).unwrap();
                Ok(Exit {
                    code: Some(0),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                })
            }
            None => Ok(Exit {
                code: Some(22),
                stdout: Vec::new(),
                stderr: b"404".to_vec(),
            }),
        }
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

/// A node whose runtime folder has `v1` current and running, with a PHP build beside the agent.
struct Box_ {
    node: Node,
}

impl Box_ {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!("orbit-agent-tool-{}", Uuid::new_v4()));
        let runtime = base.join("runtime");
        fs::create_dir_all(runtime.join("v1/bin")).unwrap();
        fs::create_dir_all(runtime.join("v1/php/8.5/bin")).unwrap();
        fs::write(runtime.join("v1").join(runtime::AGENT), "v1 binary").unwrap();
        fs::write(runtime.join("v1/php/8.5/bin/php"), "php").unwrap();
        runtime::flip(&runtime, "v1").unwrap();
        Self {
            node: Node {
                runtime,
                unit: "orbit-agent.service".into(),
                state: base.join("state"),
                project: "orbit-instances".into(),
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
        "release": {"url": "https://github.com/hardimpactdev/orbit-omega/releases/download/x/orbit-agent.tar.gz",
                    "sha256": sha, "source": "orbit-agent"},
    }))
    .unwrap()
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
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha));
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
        fs::read_to_string(b.root().join("v2/php/8.5/bin/php")).unwrap(),
        "php"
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
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v1", &"a".repeat(64)));
    assert_eq!(
        staged,
        Ok(Staged::Unchanged {
            version: "v1".into()
        })
    );
    assert_eq!(*fake.downloads.borrow(), 0);
    let err = prepare(&fake, &b.node, &b.exe(), &tool("v1", &"b".repeat(64))).unwrap_err();
    assert_eq!(err.code, "tool.agent_version_conflict");
}

#[test]
fn a_bootstrapped_version_is_recorded_when_its_binary_is_the_pin() {
    let b = Box_::new();
    let fake = Fake::default();
    let (bytes, sha) = tarball("v1 binary");
    *fake.tarball.borrow_mut() = Some(bytes);
    let staged = prepare(&fake, &b.node, &b.exe(), &tool("v1", &sha));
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
    let err = prepare(&fake, &other.node, &other.exe(), &tool("v1", &sha)).unwrap_err();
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
    let err = prepare(&fake, &b.node, &b.exe(), &tool("v2", &sha)).unwrap_err();
    assert_eq!(err.code, "tool.release_checksum_mismatch");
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
    let err = prepare(&fake, &b.node, &b.exe(), &input).unwrap_err();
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
    )
    .unwrap_err();
    assert_eq!(err.code, "tool.agent_not_in_runtime");

    fs::create_dir_all(b.root().join("v2/bin")).unwrap();
    runtime::flip(b.root(), "v2").unwrap();
    let err = prepare(&fake, &b.node, &b.exe(), &tool("v2", &"a".repeat(64))).unwrap_err();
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
        prepare(&fake, &b.node, &b.exe(), &input).unwrap_err()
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
        root: "/opt/orbit-runtime".into(),
        version: "v2".into(),
        previous: "v1".into(),
        unit: "orbit-agent.service".into(),
        project: "orbit-instances".into(),
        state: "/var/lib/orbit/agent".into(),
    };
    PENDING.with(|p| *p.borrow_mut() = Some(plan.clone()));
    assert_eq!(take_pending(), Some(plan));
    assert_eq!(take_pending(), None);
}
