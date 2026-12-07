//! Tool actions against a fake apt, dpkg, gpg and curl that keep a package database and record every command.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Duration;

use orbit_host::Exit;
use serde_json::json;

use super::*;

#[derive(Default)]
struct Fake {
    /// package → (version, held)
    packages: RefCell<BTreeMap<String, (String, bool)>>,
    /// package → offered versions; the first is the candidate.
    offered: RefCell<BTreeMap<String, Vec<String>>>,
    /// Extra packages a simulated removal would also remove.
    removes_too: RefCell<Vec<String>>,
    /// The bytes the key URL serves.
    key: RefCell<Option<Vec<u8>>>,
    update_fails: RefCell<bool>,
    /// If set, `apt-get update` fails whenever this file exists on disk (simulating a broken `.sources` file).
    broken_sources: RefCell<Option<PathBuf>>,
    gpg_missing: RefCell<bool>,
    /// The bytes a release URL serves.
    tarball: RefCell<Option<Vec<u8>>>,
    /// The unit stays inactive after a restart.
    unit_fails: RefCell<bool>,
    calls: RefCell<Vec<Vec<String>>>,
    stdins: RefCell<Vec<String>>,
}

impl Fake {
    fn has(&self, package: &str, version: &str) {
        self.packages
            .borrow_mut()
            .insert(package.into(), (version.into(), false));
    }
    fn hold(&self, package: &str, version: &str) {
        self.packages
            .borrow_mut()
            .insert(package.into(), (version.into(), true));
    }
    fn offer(&self, package: &str, versions: &[&str]) {
        self.offered.borrow_mut().insert(
            package.into(),
            versions.iter().map(|v| (*v).to_owned()).collect(),
        );
    }
    fn version(&self, package: &str) -> Option<String> {
        self.packages.borrow().get(package).map(|(v, _)| v.clone())
    }
    fn ran(&self, needle: &str) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|argv| argv.iter().any(|a| a == needle))
            .count()
    }
    fn installs(&self) -> usize {
        self.calls
            .borrow()
            .iter()
            .filter(|argv| {
                argv.iter().any(|a| a == "install") && !argv.iter().any(|a| a == "--simulate")
            })
            .count()
    }
}

fn last(argv: &[String]) -> &str {
    argv.last().map(String::as_str).unwrap_or_default()
}

impl System for Fake {
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        let has = |a: &str| argv.iter().any(|x| x == a);
        if has("/usr/bin/dpkg-query") {
            let package = last(argv);
            return match self.packages.borrow().get(package) {
                Some((version, held)) => {
                    let status = if *held {
                        "hold ok installed"
                    } else {
                        "install ok installed"
                    };
                    Ok(format!("{package}\t{status}\t{version}\n"))
                }
                None => Err(format!("dpkg-query: no packages found matching {package}")),
            };
        }
        if has("--version") {
            return Ok("apt 3.1.6 (amd64)\nmore\n".into());
        }
        if has("policy") {
            let package = last(argv);
            let candidate = self
                .offered
                .borrow()
                .get(package)
                .and_then(|v| v.first().cloned())
                .unwrap_or_else(|| "(none)".into());
            return Ok(format!(
                "{package}:\n  Installed: (none)\n  Candidate: {candidate}\n"
            ));
        }
        if has("madison") {
            let package = last(argv);
            return Ok(self
                .offered
                .borrow()
                .get(package)
                .map(|versions| {
                    versions
                        .iter()
                        .map(|v| format!(" {package} | {v} | http://archive.example resolute/main amd64 Packages\n"))
                        .collect()
                })
                .unwrap_or_default());
        }
        if has("--simulate") && has("remove") {
            let package = last(argv);
            let mut text = format!("Remv {package} [1]\n");
            for other in self.removes_too.borrow().iter() {
                text.push_str(&format!("Remv {other}:amd64 [1]\n"));
            }
            return Ok(text);
        }
        if has("--simulate") && has("install") {
            let (package, version) = last(argv).split_once('=').unwrap();
            return Ok(format!("Inst {package} ({version} archive [all])\n"));
        }
        Err(format!("unexpected read {argv:?}"))
    }

    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        let has = |a: &str| argv.iter().any(|x| x == a);
        if has("update") {
            let poisoned = self
                .broken_sources
                .borrow()
                .as_ref()
                .is_some_and(|path| path.exists());
            return if *self.update_fails.borrow() || poisoned {
                Err("E: Failed to fetch".into())
            } else {
                Ok(String::new())
            };
        }
        if has("install") {
            let (package, version) = last(argv).split_once('=').unwrap();
            self.has(package, version);
            return Ok(String::new());
        }
        if argv[0] == "/usr/bin/tar" {
            let out = std::process::Command::new("/usr/bin/tar")
                .args(&argv[1..])
                .output()
                .map_err(|e| e.to_string())?;
            return if out.status.success() {
                Ok(String::new())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).into_owned())
            };
        }
        if argv[0] == "/usr/bin/systemctl" {
            return Ok(String::new());
        }
        if has("/usr/bin/dpkg") && has("--remove") {
            self.packages.borrow_mut().remove(last(argv));
            return Ok(String::new());
        }
        Err(format!("unexpected change {argv:?}"))
    }

    fn exec(&self, _: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        let stdin = stdin
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .unwrap_or_default();
        self.stdins.borrow_mut().push(stdin.clone());
        let ok = |stdout: String| {
            Ok(Exit {
                code: Some(0),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            })
        };
        if argv[0] == "/usr/bin/curl" {
            let output = stdin
                .lines()
                .find_map(|l| l.strip_prefix("output = \""))
                .and_then(|l| l.strip_suffix('"'))
                .unwrap();
            if output.ends_with("release.tar.gz") {
                let Some(bytes) = self.tarball.borrow().clone() else {
                    return Ok(Exit {
                        code: Some(22),
                        stdout: Vec::new(),
                        stderr: b"404".to_vec(),
                    });
                };
                std::fs::write(output, bytes).unwrap();
                return ok(String::new());
            }
            let Some(bytes) = self.key.borrow().clone() else {
                return Ok(Exit {
                    code: Some(22),
                    stdout: Vec::new(),
                    stderr: b"404".to_vec(),
                });
            };
            std::fs::write(output, bytes).unwrap();
            return ok(String::new());
        }
        if argv[0] == "/usr/bin/systemctl" {
            let code = if *self.unit_fails.borrow() { 3 } else { 0 };
            return Ok(Exit {
                code: Some(code),
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        if argv[0] == "/usr/bin/gpg" && *self.gpg_missing.borrow() {
            return Ok(Exit {
                code: Some(127),
                stdout: Vec::new(),
                stderr: b"timeout: failed to run command".to_vec(),
            });
        }
        if argv[0] == "/usr/bin/gpg" {
            let out = std::process::Command::new("/usr/bin/gpg")
                .args(&argv[1..])
                .output()
                .map_err(|e| e.to_string())?;
            return Ok(Exit {
                code: out.status.code(),
                stdout: out.stdout,
                stderr: out.stderr,
            });
        }
        Err(format!("unexpected exec {argv:?}"))
    }
}

struct Root(PathBuf);
impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn root() -> Root {
    let path = std::env::temp_dir().join(format!("orbit-tools-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&path).unwrap();
    Root(path)
}

/// Waits without sleeping: time stands still.
struct NoWait;
impl Wait for NoWait {
    fn elapsed(&self) -> Duration {
        Duration::ZERO
    }
    fn sleep(&self, _: Duration) {}
}

/// Processes that run whatever version is installed, healthy when `healthy` says so, and log each restart with it.
struct FakeChecks<'a> {
    healthy: Box<dyn Fn() -> bool + 'a>,
    restarts: RefCell<Vec<String>>,
}

impl<'a> FakeChecks<'a> {
    fn new(healthy: impl Fn() -> bool + 'a) -> Self {
        Self {
            healthy: Box::new(healthy),
            restarts: RefCell::new(Vec::new()),
        }
    }
}

struct FakeProcess<'a, 'b> {
    checks: &'b FakeChecks<'a>,
    name: String,
    reads: u32,
}

impl Checked for FakeProcess<'_, '_> {
    fn label(&self) -> String {
        self.name.clone()
    }
    fn restart(&mut self) -> Result<(), String> {
        let state = if (self.checks.healthy)() {
            "healthy"
        } else {
            "broken"
        };
        self.checks
            .restarts
            .borrow_mut()
            .push(format!("{} {state}", self.name));
        Ok(())
    }
    fn read(&mut self) -> Result<check::Run, String> {
        self.reads += 1;
        // A broken program exits and systemd starts it again: every read sees a new start.
        let start = if (self.checks.healthy)() {
            0
        } else {
            self.reads
        };
        Ok(check::Run {
            up: true,
            start: start.to_string(),
        })
    }
    fn health(&mut self) -> Option<Result<(), String>> {
        None
    }
    fn health_within(&self) -> Duration {
        Duration::ZERO
    }
}

impl Checks for FakeChecks<'_> {
    fn targets(&self, processes: &[Dependent]) -> Result<Vec<Box<dyn Checked + '_>>, ToolError> {
        Ok(processes
            .iter()
            .map(|p| {
                Box::new(FakeProcess {
                    checks: self,
                    name: p.name.clone(),
                    reads: 0,
                }) as Box<dyn Checked + '_>
            })
            .collect())
    }
    fn wait(&self) -> &dyn Wait {
        &NoWait
    }
    fn timing(&self) -> Timing {
        Timing::DEFAULT
    }
}

/// Processes that are always healthy.
struct Healthy;
impl Checks for Healthy {
    fn targets(&self, processes: &[Dependent]) -> Result<Vec<Box<dyn Checked + '_>>, ToolError> {
        assert!(
            processes.is_empty(),
            "a test with Processes names its checks"
        );
        Ok(Vec::new())
    }
    fn wait(&self) -> &dyn Wait {
        &NoWait
    }
    fn timing(&self) -> Timing {
        Timing::DEFAULT
    }
}

fn apt<'a>(fake: &'a Fake, root: &Root) -> Apt<'a, Fake> {
    Apt {
        system: fake,
        root: root.0.clone(),
        prefix: "orbit".into(),
        checks: &Healthy,
        reserved: reserved::Reserved::new(),
    }
}

fn tool(params: Value) -> ToolInput {
    let mut base = json!({"manager": "apt", "package": "ripgrep"});
    for (k, v) in params.as_object().unwrap() {
        base[k] = v.clone();
    }
    serde_json::from_value(base).unwrap()
}

/// GitHub CLI's keyring as `cli.github.com` serves it: two primary keys, the expired `2C61…6059` and the current
/// `7F38…3325`, each with an encryption subkey.
const TWO_KEYS: &[u8] = include_bytes!("fixtures/githubcli-archive-keyring.gpg");
/// The current GitHub CLI key alone, armored.
const ARMORED: &[u8] = include_bytes!("fixtures/githubcli-current-key.asc");
const FP: &str = "7F38BBB59D064DBCB3D84D725612B36462313325";
const SUBKEY: &str = "B84252FAAA164D9EBEA2E2C1F4CAB2C46C97E579";
const OLD_FP: &str = "2C6106201985B60E6C7AC87323F3D4EA75716059";
const OLD_SUBKEY: &str = "5700BAB26C8DE75F3EE323FEE5FAF19590714157";

/// The primary and subkey fingerprints real gpg reads from `path`.
fn keys_in(path: &Path) -> Vec<String> {
    let home = root();
    let out = std::process::Command::new("/usr/bin/gpg")
        .args(["--batch", "--homedir"])
        .arg(&home.0)
        .args(["--show-keys", "--with-colons"])
        .arg(path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("fpr:"))
        .map(|l| l.trim_matches(':').to_owned())
        .collect()
}

fn repository_value() -> Value {
    json!({
        "name": "rex",
        "uris": ["https://apt.example.com/rex"],
        "suites": ["stable"],
        "components": ["main"],
        "signing_key": {"url": "https://user:tok3n@apt.example.com/rex.asc", "fingerprint": FP},
    })
}

#[test]
fn install_writes_the_candidate_and_a_repeat_changes_nothing() {
    let (fake, root) = (Fake::default(), root());
    fake.offer("ripgrep", &["14.1.1-1"]);
    let apt = apt(&fake, &root);
    let out = write(&apt, Kind::Install, &tool(json!({})), true).unwrap();
    assert_eq!(out["outcome"], "applied");
    assert_eq!(out["installed_version"], "14.1.1-1");
    assert_eq!(out["manager_version"], "apt 3.1.6 (amd64)");
    assert_eq!(out["acquired"], true);
    assert_eq!(fake.version("ripgrep").as_deref(), Some("14.1.1-1"));
    assert_eq!(fake.ran("update"), 1);

    let out = write(
        &apt,
        Kind::Install,
        &tool(json!({"package_owned": true})),
        true,
    )
    .unwrap();
    assert_eq!(out["outcome"], "unchanged");
    assert_eq!(fake.installs(), 1, "a repeat writes nothing");
}

#[test]
fn install_never_takes_over_a_package_orbit_does_not_own() {
    let (fake, root) = (Fake::default(), root());
    fake.has("ripgrep", "14.0");
    let error = write(&apt(&fake, &root), Kind::Install, &tool(json!({})), true).unwrap_err();
    assert_eq!(error.code, "tool.package_already_installed");
    assert_eq!(fake.installs(), 0);
    assert_eq!(
        fake.ran("update"),
        0,
        "the refusal comes before any apt change"
    );
}

#[test]
fn a_pin_installs_exactly_that_version_or_refuses() {
    let (fake, root) = (Fake::default(), root());
    fake.offer("ripgrep", &["14.1.1-1", "13.0.0-4"]);
    let apt = apt(&fake, &root);
    let out = write(
        &apt,
        Kind::Install,
        &tool(json!({"desired_version": "13.0.0-4"})),
        true,
    )
    .unwrap();
    assert_eq!(out["installed_version"], "13.0.0-4");
    let error = write(
        &apt,
        Kind::Update,
        &tool(json!({"desired_version": "9.9", "package_owned": true})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.desired_version_unavailable");
    assert_eq!(fake.version("ripgrep").as_deref(), Some("13.0.0-4"));
}

#[test]
fn update_moves_an_owned_package_to_the_candidate() {
    let (fake, root) = (Fake::default(), root());
    fake.has("ripgrep", "13.0.0-4");
    fake.offer("ripgrep", &["14.1.1-1"]);
    let apt = apt(&fake, &root);
    let error = write(&apt, Kind::Update, &tool(json!({})), true).unwrap_err();
    assert_eq!(
        error.code, "tool.state_invalid",
        "an update needs ownership"
    );
    let out = write(
        &apt,
        Kind::Update,
        &tool(json!({"package_owned": true})),
        true,
    )
    .unwrap();
    assert_eq!(
        (out["outcome"].as_str(), out["installed_version"].as_str()),
        (Some("applied"), Some("14.1.1-1"))
    );
    let out = write(
        &apt,
        Kind::Update,
        &tool(json!({"package_owned": true})),
        true,
    )
    .unwrap();
    assert_eq!(out["outcome"], "unchanged");
    fake.packages.borrow_mut().clear();
    let error = write(
        &apt,
        Kind::Update,
        &tool(json!({"package_owned": true})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.version_probe_failed");
}

#[test]
fn a_held_package_changes_only_when_it_is_already_right() {
    let (fake, root) = (Fake::default(), root());
    fake.hold("ripgrep", "13.0");
    fake.offer("ripgrep", &["14.0"]);
    let apt = apt(&fake, &root);
    let out = write(
        &apt,
        Kind::Update,
        &tool(json!({"package_owned": true})),
        true,
    )
    .unwrap();
    assert_eq!(
        (out["outcome"].as_str(), out["held"].as_bool()),
        (Some("unchanged"), Some(true))
    );
    let error = write(
        &apt,
        Kind::Update,
        &tool(json!({"package_owned": true, "desired_version": "14.0"})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.package_held");
    assert_eq!(fake.installs(), 0);
}

#[test]
fn a_failed_index_refresh_writes_nothing() {
    let (fake, root) = (Fake::default(), root());
    fake.offer("ripgrep", &["14.0"]);
    *fake.update_fails.borrow_mut() = true;
    let error = write(&apt(&fake, &root), Kind::Install, &tool(json!({})), true).unwrap_err();
    assert_eq!(error.code, "tool.apt_update_failed");
    assert_eq!(fake.installs(), 0);
}

#[test]
fn only_apt_writes_and_input_is_checked_first() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let error = write(&apt, Kind::Install, &tool(json!({"manager": "brew"})), true).unwrap_err();
    assert_eq!(error.code, "tool.manager_unsupported");
    let error = write(
        &apt,
        Kind::Install,
        &tool(json!({"package": "rm -rf"})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.package_invalid");
    assert!(fake.calls.borrow().is_empty());
}

#[test]
fn removal_removes_only_the_package_and_refuses_a_wider_plan() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    fake.has("ripgrep", "14.0");
    fake.removes_too.borrow_mut().push("libpcre2".into());
    let error = remove(&apt, &tool(json!({"package_owned": true}))).unwrap_err();
    assert_eq!(error.code, "tool.removal_plan_unsafe");
    assert!(fake.version("ripgrep").is_some());
    fake.removes_too.borrow_mut().clear();
    let out = remove(&apt, &tool(json!({"package_owned": true}))).unwrap();
    assert_eq!(
        (out["outcome"].as_str(), out["package_removed"].as_bool()),
        (Some("applied"), Some(true))
    );
    assert!(fake.version("ripgrep").is_none());
    let out = remove(&apt, &tool(json!({"package_owned": true}))).unwrap();
    assert_eq!(out["outcome"], "unchanged");
}

#[test]
fn removal_never_touches_a_package_orbit_does_not_own_or_one_that_is_held() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    fake.has("ripgrep", "14.0");
    let out = remove(&apt, &tool(json!({}))).unwrap();
    assert_eq!(out["outcome"], "record_only");
    assert!(fake.version("ripgrep").is_some());
    assert!(fake.calls.borrow().is_empty(), "no package read or plan");
    fake.hold("ripgrep", "14.0");
    let error = remove(&apt, &tool(json!({"package_owned": true}))).unwrap_err();
    assert_eq!(error.code, "tool.package_held");
    assert_eq!(fake.ran("--remove"), 0);
}

fn read(path: PathBuf) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

#[test]
fn a_repository_publishes_only_a_verified_key_and_the_url_stays_out_of_argv() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let repo: Repository = serde_json::from_value(repository_value()).unwrap();
    *fake.key.borrow_mut() = Some(ARMORED.to_vec());
    let out = apt.publish(&repo, &["rex".into()]).unwrap();
    assert_eq!(out["status"], "ready");
    assert_eq!(out["key_changed"], true);
    let keyring = fs::read(apt.keyring("rex")).unwrap();
    assert!(
        !keyring.starts_with(b"-----BEGIN"),
        "an armored key is written binary"
    );
    assert_eq!(keys_in(&apt.keyring("rex")), [FP, SUBKEY]);
    assert_eq!(
        read(apt.sources("rex")),
        "Types: deb\nURIs: https://apt.example.com/rex\nSuites: stable\nComponents: main\nSigned-By: /etc/apt/keyrings/orbit-rex.gpg\n"
    );
    assert!(
        read(apt.preferences_file("rex"))
            .starts_with("Package: rex\nPin: origin \"apt.example.com\"\nPin-Priority: 990\n")
    );
    for argv in fake.calls.borrow().iter() {
        assert!(
            !argv.iter().any(|a| a.contains("tok3n")),
            "a secret in argv: {argv:?}"
        );
    }
    assert!(
        fake.stdins
            .borrow()
            .iter()
            .any(|s| s.contains("url = \"https://user:tok3n@"))
    );
    let update = fake
        .calls
        .borrow()
        .iter()
        .find(|a| a.iter().any(|x| x == "update"))
        .cloned()
        .unwrap();
    assert!(
        update
            .iter()
            .any(|a| a.ends_with("/etc/apt/sources.list.d/orbit-rex.sources")),
        "{update:?}"
    );

    // A repeat with the same key fetches nothing.
    fake.calls.borrow_mut().clear();
    let out = apt.publish(&repo, &["rex".into()]).unwrap();
    assert_eq!(out["key_changed"], false);
    assert_eq!(fake.ran("/usr/bin/curl"), 0);
}

#[test]
fn a_keyring_with_two_primary_keys_publishes_only_the_recorded_one() {
    for (recorded, subkey) in [(FP, SUBKEY), (OLD_FP, OLD_SUBKEY)] {
        let (fake, root) = (Fake::default(), root());
        let apt = apt(&fake, &root);
        let mut value = repository_value();
        value["signing_key"]["fingerprint"] = json!(recorded);
        let repo: Repository = serde_json::from_value(value).unwrap();
        *fake.key.borrow_mut() = Some(TWO_KEYS.to_vec());
        let out = apt.publish(&repo, &[]).unwrap();
        assert_eq!(out["key_changed"], true);
        assert_eq!(
            keys_in(&apt.keyring("rex")),
            [recorded, subkey],
            "the other primary key never reaches apt"
        );

        // A repeat reads the one-key keyring as the recorded key and fetches nothing.
        fake.calls.borrow_mut().clear();
        assert_eq!(apt.publish(&repo, &[]).unwrap()["key_changed"], false);
        assert_eq!(fake.ran("/usr/bin/curl"), 0);
    }
}

#[test]
fn a_key_with_another_fingerprint_writes_nothing() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let mut value = repository_value();
    value["signing_key"]["fingerprint"] = json!("AB".repeat(20));
    let repo: Repository = serde_json::from_value(value).unwrap();
    *fake.key.borrow_mut() = Some(TWO_KEYS.to_vec());
    let error = apt.publish(&repo, &[]).unwrap_err();
    assert_eq!(error.code, "tool.repository_key_mismatch");
    for path in [
        apt.keyring("rex"),
        apt.sources("rex"),
        apt.preferences_file("rex"),
    ] {
        assert!(!path.exists(), "{path:?}");
    }
    *fake.key.borrow_mut() = None;
    assert_eq!(
        apt.publish(&repo, &[]).unwrap_err().code,
        "tool.repository_unavailable"
    );
}

#[test]
fn a_private_repository_login_goes_to_a_root_only_file() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let mut value = repository_value();
    value["auth"] = json!({"login": "robot", "password": "pa55word"});
    let repo: Repository = serde_json::from_value(value).unwrap();
    *fake.key.borrow_mut() = Some(TWO_KEYS.to_vec());
    apt.publish(&repo, &[]).unwrap();
    let auth = apt.auth("rex");
    assert_eq!(
        read(auth.clone()),
        "machine apt.example.com/rex login robot password pa55word\n"
    );
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(
        fs::metadata(&auth).unwrap().permissions().mode() & 0o777,
        0o600
    );
    for argv in fake.calls.borrow().iter() {
        assert!(!argv.iter().any(|a| a.contains("pa55word")), "{argv:?}");
    }
    let out = apt.unpublish("rex").unwrap();
    assert_eq!(out["removed"].as_array().unwrap().len(), 4);
    assert!(!auth.exists() && !apt.sources("rex").exists());
}

#[test]
fn a_tool_from_a_repository_is_preferred_only_once_verified() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    fake.offer("rex", &["0.9.0"]);
    let input = tool(
        json!({"package": "rex", "repository": repository_value(), "repository_packages": ["rex"]}),
    );
    write(&apt, Kind::Install, &input, true).unwrap();
    assert!(read(apt.preferences_file("rex")).starts_with("Package: rex\n"));
    let policy = fake
        .calls
        .borrow()
        .iter()
        .find(|a| a.iter().any(|x| x == "policy"))
        .cloned()
        .unwrap();
    assert!(
        policy.iter().any(|a| a == "Dir::State::status=/dev/null"),
        "the candidate comes from the repository alone"
    );

    // A refused write leaves the package out of the preference.
    let fresh = Fake::default();
    fresh.offer("rex", &["0.9.0"]);
    *fresh.update_fails.borrow_mut() = true;
    let apt = Apt {
        system: &fresh,
        root: apt.root.clone(),
        prefix: "orbit".into(),
        checks: &Healthy,
        reserved: reserved::Reserved::new(),
    };
    write(&apt, Kind::Install, &input, true).unwrap_err();
    assert_eq!(
        read(apt.preferences_file("rex")),
        "Package: *\nPin: origin \"apt.example.com\"\nPin-Priority: 1\n"
    );

    // Removal repins the members that stay.
    fresh.has("rex", "0.9.0");
    remove(&apt, &tool(json!({"package": "rex", "package_owned": true, "repository": repository_value(), "repository_packages": ["rex"]})))
        .unwrap();
    assert_eq!(
        read(apt.preferences_file("rex")),
        "Package: *\nPin: origin \"apt.example.com\"\nPin-Priority: 1\n"
    );
}

#[test]
fn converge_publishes_first_judges_each_tool_and_refreshes_once() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    fake.offer("ripgrep", &["14.0"]);
    fake.offer("jq", &["1.7"]);
    fake.has("fd-find", "9.0");
    let input: ConvergeInput = serde_json::from_value(json!({
        "repositories": [{"repository": repository_value(), "packages": []}],
        "tools": [
            {"id": 1, "manager": "apt", "package": "ripgrep", "package_owned": true},
            {"id": 2, "manager": "apt", "package": "jq", "desired_version": "1.7", "package_owned": true},
            {"id": 3, "manager": "apt", "package": "fd-find"},
            {"id": 4, "manager": "apt", "package": "rex", "repository": repository_value(), "repository_packages": ["rex"]},
        ],
        "removed_repositories": ["old"],
    }))
    .unwrap();
    let out = converge(&apt, &input).unwrap();
    assert_eq!(out["repositories"][0]["status"], "failed", "no key served");
    assert_eq!(
        out["repositories"][1],
        json!({"name": "old", "status": "removed"})
    );
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(
        (tools[0]["id"].as_u64(), tools[0]["outcome"].as_str()),
        (Some(1), Some("applied"))
    );
    assert_eq!(tools[1]["installed_version"], "1.7");
    assert_eq!(tools[2]["error_code"], "tool.package_already_installed");
    assert_eq!(tools[3]["error_code"], "tool.repository_failed");
    assert_eq!(out["changed"], 2);
    assert_eq!(fake.ran("update"), 1, "one index refresh for every Tool");
    let out = converge(&apt, &input).unwrap();
    assert_eq!(out["changed"], 0, "a repeat changes nothing");
}

#[test]
fn a_node_without_gpg_is_told_so_and_nothing_is_written() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let repo: Repository = serde_json::from_value(repository_value()).unwrap();
    *fake.key.borrow_mut() = Some(TWO_KEYS.to_vec());
    *fake.gpg_missing.borrow_mut() = true;
    let error = apt.publish(&repo, &[]).unwrap_err();
    assert_eq!(error.code, "tool.repository_failed");
    assert!(error.detail.contains("gnupg"), "{}", error.detail);
    assert!(!apt.sources("rex").exists() && !apt.preferences_file("rex").exists());
}

/// A `.tar.gz` holding `conn-server/conn-server`, a script that prints `version`.
fn tarball(version: &str) -> (Vec<u8>, String) {
    tarball_with(version, 0o755)
}

fn tarball_with(version: &str, mode: u32) -> (Vec<u8>, String) {
    let dir = std::env::temp_dir().join(format!("orbit-release-src-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(dir.join("conn-server")).unwrap();
    let binary = dir.join("conn-server/conn-server");
    fs::write(&binary, format!("#!/bin/sh\necho {version}\n")).unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&binary, fs::Permissions::from_mode(mode)).unwrap();
    let out = dir.join("out.tar.gz");
    let made = std::process::Command::new("/usr/bin/tar")
        .args(["-czf"])
        .arg(&out)
        .arg("-C")
        .arg(&dir)
        .arg("conn-server")
        .status()
        .unwrap();
    assert!(made.success());
    let bytes = fs::read(&out).unwrap();
    let _ = fs::remove_dir_all(&dir);
    use sha2::Digest as _;
    let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
    (bytes, sha)
}

fn release_tool(version: &str, sha: &str, owned: bool) -> ToolInput {
    serde_json::from_value(json!({
        "manager": "release", "package": "conn-server", "desired_version": version, "package_owned": owned,
        "release": {"url": "https://github.com/nckrtl/conn/releases/download/x.tar.gz", "sha256": sha,
                    "source": "conn-server/conn-server", "unit": "conn-server.service"},
    }))
    .unwrap()
}

#[test]
fn a_release_tool_installs_checks_its_digest_switches_and_restarts() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let (bytes, sha) = tarball("0.7.1");
    *fake.tarball.borrow_mut() = Some(bytes);
    let out = write(
        &apt,
        Kind::Install,
        &release_tool("0.7.1", &sha, false),
        true,
    )
    .unwrap();
    assert_eq!(out["outcome"], "applied");
    assert_eq!(out["installed_version"], "0.7.1");
    assert_eq!(out["source_sha256"], json!(sha));
    assert!(out["binary_sha256"].as_str().is_some_and(|d| d.len() == 64));
    assert_eq!(out["restarted"], true);
    let link = root.0.join("opt/orbit/tools/bin/conn-server");
    let target = fs::read_link(&link).unwrap();
    assert!(
        target.starts_with(root.0.join("opt/orbit/tools/conn-server")),
        "{target:?}"
    );
    assert_eq!(fake.ran("restart"), 1);
    assert_eq!(fake.ran("update"), 0, "a release Tool needs no apt");

    // Idempotent: the same pin changes nothing and restarts nothing.
    let out = write(
        &apt,
        Kind::Converge,
        &release_tool("0.7.1", &sha, true),
        true,
    )
    .unwrap();
    assert_eq!(
        (out["outcome"].as_str(), out["restarted"].as_bool()),
        (Some("unchanged"), Some(false))
    );
    assert_eq!(fake.ran("restart"), 1);
}

#[test]
fn a_release_with_another_digest_or_layout_keeps_the_old_link() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let (old, old_sha) = tarball("0.7.0");
    *fake.tarball.borrow_mut() = Some(old);
    write(
        &apt,
        Kind::Install,
        &release_tool("0.7.0", &old_sha, false),
        true,
    )
    .unwrap();
    let link = root.0.join("opt/orbit/tools/bin/conn-server");
    let before = fs::read_link(&link).unwrap();

    let (new, _) = tarball("0.7.1");
    *fake.tarball.borrow_mut() = Some(new.clone());
    let error = write(
        &apt,
        Kind::Update,
        &release_tool("0.7.1", &"0".repeat(64), true),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.release_checksum_mismatch");
    assert_eq!(fs::read_link(&link).unwrap(), before);

    let (plain, plain_sha) = tarball_with("0.7.1", 0o644);
    *fake.tarball.borrow_mut() = Some(plain);
    let error = write(
        &apt,
        Kind::Update,
        &release_tool("0.7.1", &plain_sha, true),
        true,
    )
    .unwrap_err();
    assert_eq!(
        error.code, "tool.release_layout_mismatch",
        "the binary must be executable"
    );
    assert_eq!(fs::read_link(&link).unwrap(), before);

    let folders = fs::read_dir(root.0.join("opt/orbit/tools/conn-server"))
        .unwrap()
        .count();
    assert_eq!(folders, 1, "failed runs leave no folders behind");
}

#[test]
fn a_unit_that_does_not_come_back_gets_the_old_binary() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let (old, old_sha) = tarball("0.7.0");
    *fake.tarball.borrow_mut() = Some(old);
    write(
        &apt,
        Kind::Install,
        &release_tool("0.7.0", &old_sha, false),
        true,
    )
    .unwrap();
    let link = root.0.join("opt/orbit/tools/bin/conn-server");
    let before = fs::read_link(&link).unwrap();
    let (new, new_sha) = tarball("0.7.1");
    *fake.tarball.borrow_mut() = Some(new);
    *fake.unit_fails.borrow_mut() = true;
    let error = write(
        &apt,
        Kind::Update,
        &release_tool("0.7.1", &new_sha, true),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.release_restart_failed");
    assert_eq!(fs::read_link(&link).unwrap(), before);
    assert_eq!(
        fs::read_dir(root.0.join("opt/orbit/tools/conn-server"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn a_release_link_orbit_did_not_make_is_refused_and_removal_drops_only_orbits_folders() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let bin = root.0.join("opt/orbit/tools/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::write(bin.join("conn-server"), "hand-made").unwrap();
    let (bytes, sha) = tarball("0.7.1");
    *fake.tarball.borrow_mut() = Some(bytes);
    let error = write(
        &apt,
        Kind::Install,
        &release_tool("0.7.1", &sha, false),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.release_destination_unmanaged");
    fs::remove_file(bin.join("conn-server")).unwrap();

    write(
        &apt,
        Kind::Install,
        &release_tool("0.7.1", &sha, false),
        true,
    )
    .unwrap();
    let out = remove(&apt, &release_tool("0.7.1", &sha, true)).unwrap();
    assert_eq!(out["outcome"], "applied");
    assert!(!bin.join("conn-server").exists());
    assert!(!root.0.join("opt/orbit/tools/conn-server").exists());
    assert_eq!(fake.ran("stop"), 0, "removal leaves the unit as it is");
}

fn agent_tool() -> serde_json::Value {
    json!({
        "id": 9, "manager": "agent", "package": "orbit-agent", "desired_version": "v2", "package_owned": true,
        "release": {"url": "https://example.test/orbit-agent.tar.gz", "sha256": "a".repeat(64), "source": "orbit-agent"},
    })
}

#[test]
fn the_agent_tool_is_core_and_is_never_removed() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let input: ToolInput = serde_json::from_value(agent_tool()).unwrap();
    let error = remove(&apt, &input).unwrap_err();
    assert_eq!(error.code, "tool.core");
    assert!(fake.calls.borrow().is_empty(), "nothing ran");
    let error = remove_action(&crate::executor::tests::ctx(), &agent_tool()).unwrap_err();
    assert!(error.starts_with("tool.core: "), "{error}");
}

#[test]
fn converge_hands_the_agent_tool_to_the_agent_manager_last() {
    // Here the agent does not run from an agent folder (or not under systemd), so the agent manager refuses before it
    // downloads anything; its `tool.agent_*` code shows where the Tool went.
    let ctx = crate::executor::tests::ctx();
    let out = converge_action(&ctx, &json!({"tools": [agent_tool(), agent_tool()]})).unwrap();
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0]["id"], 9);
    assert!(
        tools[0]["error_code"]
            .as_str()
            .is_some_and(|c| c.starts_with("tool.agent_")),
        "{out}"
    );
    assert_eq!(tools[1]["error_code"], "tool.invalid");
    assert_eq!(out["changed"], 0);
    let error = install_action(&ctx, &agent_tool()).unwrap_err();
    assert!(error.starts_with("tool.agent_"), "{error}");
}

fn with_processes(mut tool: ToolInput) -> ToolInput {
    tool.processes = serde_json::from_value(json!([
        {"process_id": 3, "name": "web"},
        {"process_id": 4, "name": "worker", "instance_id": 9, "health_check": {"command": ["/usr/bin/true"]}},
    ]))
    .unwrap();
    tool
}

#[test]
fn a_release_update_restarts_and_checks_every_process_that_uses_the_tool() {
    let (fake, root) = (Fake::default(), root());
    let link = root.0.join("opt/orbit/tools/bin/conn-server");
    let watched = link.clone();
    // A Process runs whatever the link points at; 0.7.1's binary exits at once.
    let checks = FakeChecks::new(move || {
        !fs::read_to_string(&watched).is_ok_and(|text| text.contains("0.7.1"))
    });
    let apt = Apt {
        checks: &checks,
        ..apt(&fake, &root)
    };
    let (old, old_sha) = tarball("0.7.0");
    *fake.tarball.borrow_mut() = Some(old);
    write(
        &apt,
        Kind::Install,
        &release_tool("0.7.0", &old_sha, false),
        true,
    )
    .unwrap();
    let before = fs::read_link(&link).unwrap();
    let (good, good_sha) = tarball("0.7.2");
    *fake.tarball.borrow_mut() = Some(good);
    let out = write(
        &apt,
        Kind::Update,
        &with_processes(release_tool("0.7.2", &good_sha, true)),
        true,
    )
    .unwrap();
    assert_eq!(out["installed_version"], "0.7.2");
    assert_eq!(*checks.restarts.borrow(), ["web healthy", "worker healthy"]);

    // A version whose binary exits: the link and the Processes go back to 0.7.2.
    checks.restarts.borrow_mut().clear();
    let running = fs::read_link(&link).unwrap();
    assert_ne!(running, before);
    let (bad, bad_sha) = tarball("0.7.1");
    *fake.tarball.borrow_mut() = Some(bad);
    let error = write(
        &apt,
        Kind::Update,
        &with_processes(release_tool("0.7.1", &bad_sha, true)),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.upgrade_rolled_back", "{error}");
    assert!(error.detail.contains("web stopped or restarted"), "{error}");
    assert_eq!(fs::read_link(&link).unwrap(), running);
    assert_eq!(
        *checks.restarts.borrow(),
        ["web broken", "web healthy", "worker healthy"]
    );
    assert_eq!(
        fs::read_dir(root.0.join("opt/orbit/tools/conn-server"))
            .unwrap()
            .count(),
        2,
        "the failed version's folder is gone; 0.7.0 and 0.7.2 stay"
    );
}

#[test]
fn an_apt_update_that_breaks_a_process_reinstalls_the_previous_version_when_offered() {
    let (fake, root) = (Fake::default(), root());
    let checks = FakeChecks::new(|| fake.version("jq").as_deref() != Some("1.8"));
    let apt = Apt {
        checks: &checks,
        ..apt(&fake, &root)
    };
    fake.has("jq", "1.7");
    fake.offer("jq", &["1.8", "1.7"]);
    let jq = || {
        with_processes(tool(
            json!({"package": "jq", "package_owned": true, "desired_version": "1.8"}),
        ))
    };
    let error = write(&apt, Kind::Update, &jq(), true).unwrap_err();
    assert_eq!(error.code, "tool.upgrade_rolled_back", "{error}");
    assert_eq!(fake.version("jq").as_deref(), Some("1.7"));

    // The repository no longer offers 1.7: the new version stays and the Gateway is told.
    fake.offer("jq", &["1.8"]);
    let error = write(&apt, Kind::Update, &jq(), true).unwrap_err();
    assert_eq!(error.code, "tool.rollback_unavailable", "{error}");
    assert!(
        error.detail.contains("jq=1.7 is no longer offered"),
        "{error}"
    );
    assert_eq!(fake.version("jq").as_deref(), Some("1.8"));
}

#[test]
fn a_tool_names_its_processes_by_their_units() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    let mut bad = tool(json!({"package": "jq", "package_owned": true}));
    bad.processes = serde_json::from_value(json!([{"process_id": 0, "name": "web"}])).unwrap();
    assert_eq!(
        write(&apt, Kind::Install, &bad, true).unwrap_err().code,
        "tool.invalid"
    );
}

/// An apt with the node's real reserved packages.
fn guarded<'a>(fake: &'a Fake, root: &Root) -> Apt<'a, Fake> {
    Apt {
        reserved: reserved::reserved(&crate::executor::roles::tests::settings("orbit")),
        ..apt(fake, root)
    }
}

#[test]
fn a_tool_never_writes_a_role_owned_package() {
    let (fake, root) = (Fake::default(), root());
    fake.has("caddy", "2.11.7");
    fake.offer("caddy", &["2.11.8"]);
    let apt = guarded(&fake, &root);
    for kind in [Kind::Install, Kind::Update, Kind::Converge] {
        let error = write(
            &apt,
            kind,
            &tool(json!({"package": "caddy", "package_owned": true})),
            true,
        )
        .unwrap_err();
        assert_eq!(error.code, "tool.package_role_owned", "{kind:?}");
    }
    let error = remove(
        &apt,
        &tool(json!({"package": "caddy", "package_owned": true})),
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.package_role_owned");
    assert!(
        fake.calls.borrow().is_empty(),
        "the refusal comes before any apt read"
    );
    assert_eq!(fake.version("caddy").as_deref(), Some("2.11.7"));
    // A record Orbit never owned is only forgotten: the package stays.
    let out = remove(&apt, &tool(json!({"package": "caddy"}))).unwrap();
    assert_eq!(out["outcome"], "record_only");
}

#[test]
fn a_tool_never_writes_a_host_protected_package() {
    let (fake, root) = (Fake::default(), root());
    fake.offer("openssh-server", &["1:10.0p1-5"]);
    let apt = guarded(&fake, &root);
    let error = write(
        &apt,
        Kind::Install,
        &tool(json!({"package": "openssh-server"})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.package_protected");
    fake.has("sudo", "1.9.16");
    let error = remove(
        &apt,
        &tool(json!({"package": "sudo", "package_owned": true})),
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.package_protected");
    assert_eq!(fake.installs() + fake.ran("--remove"), 0);
    // Anything else is a Tool's to write.
    fake.offer("ripgrep", &["14.1.1-1"]);
    assert_eq!(
        write(&apt, Kind::Install, &tool(json!({})), true).unwrap()["outcome"],
        "applied"
    );
}

#[test]
fn a_constrained_install_takes_the_candidate_only_inside_the_constraint() {
    let (fake, root) = (Fake::default(), root());
    fake.offer("ripgrep", &["14.1.1-1", "13.0.0-4"]);
    let apt = apt(&fake, &root);
    let error = write(
        &apt,
        Kind::Install,
        &tool(json!({"version_constraint": "^13.0"})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.version_constraint_blocked");
    assert_eq!(fake.installs(), 0);
    let out = write(
        &apt,
        Kind::Install,
        &tool(json!({"version_constraint": ">=14.0 <15"})),
        true,
    )
    .unwrap();
    assert_eq!(out["installed_version"], "14.1.1-1");
    let error = write(
        &apt,
        Kind::Install,
        &tool(json!({"version_constraint": "^14 ||"})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.constraint_invalid");
}

#[test]
fn a_constrained_update_stops_at_a_candidate_outside_it() {
    let (fake, root) = (Fake::default(), root());
    fake.has("ripgrep", "14.0.0-1");
    fake.offer("ripgrep", &["15.0.0-1", "14.0.0-1"]);
    let apt = apt(&fake, &root);
    let out = write(
        &apt,
        Kind::Update,
        &tool(json!({"package_owned": true, "version_constraint": "^14"})),
        true,
    )
    .unwrap();
    assert_eq!(
        (out["outcome"].as_str(), out["installed_version"].as_str()),
        (Some("blocked_by_constraint"), Some("14.0.0-1"))
    );
    assert_eq!(fake.installs(), 0);
    // An exact version outside the constraint is refused, not skipped.
    let error = write(
        &apt,
        Kind::Update,
        &tool(json!({"package_owned": true, "version_constraint": "^14", "desired_version": "15.0.0-1"})),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.version_constraint_blocked");
    // An installed version outside the constraint, or one that is not SemVer, is refused before apt runs.
    let error = write(
        &apt,
        Kind::Converge,
        &tool(json!({"package_owned": true, "version_constraint": "^13"})),
        false,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.installed_version_constraint_violated");
    fake.has("ripgrep", "1:9.6p1-3");
    let error = write(
        &apt,
        Kind::Converge,
        &tool(json!({"package_owned": true, "version_constraint": "^9"})),
        false,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.installed_version_unparseable");
}

struct MissingTarget;
impl Checks for MissingTarget {
    fn targets(&self, _: &[Dependent]) -> Result<Vec<Box<dyn Checked + '_>>, ToolError> {
        Err(ToolError::new(
            "tool.target_unavailable",
            "process.target_unavailable: the Instance container does not exist on this node",
        ))
    }
    fn wait(&self) -> &dyn Wait {
        &NoWait
    }
    fn timing(&self) -> Timing {
        Timing::DEFAULT
    }
}

#[test]
fn missing_dependent_target_leaves_old_release_live_and_runnable() {
    let (fake, root) = (Fake::default(), root());
    let link = root.0.join("opt/orbit/tools/bin/conn-server");
    let (old, old_sha) = tarball("1.0.0");
    *fake.tarball.borrow_mut() = Some(old);
    write(
        &apt(&fake, &root),
        Kind::Install,
        &release_tool("1.0.0", &old_sha, false),
        true,
    )
    .unwrap();
    let before = fs::read_link(&link).unwrap();
    let curls_before = fake.ran("/usr/bin/curl");

    let (new, new_sha) = tarball("1.1.0");
    *fake.tarball.borrow_mut() = Some(new);
    let apt = Apt {
        checks: &MissingTarget,
        ..apt(&fake, &root)
    };
    let error = write(
        &apt,
        Kind::Update,
        &with_processes(release_tool("1.1.0", &new_sha, true)),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.target_unavailable", "{error}");
    assert_eq!(fs::read_link(&link).unwrap(), before, "link never moved");
    assert!(
        fs::read_to_string(&link).unwrap().contains("1.0.0"),
        "old release binary is still present and runnable"
    );
    assert_eq!(
        fake.ran("/usr/bin/curl"),
        curls_before,
        "missing target refuses before downloading"
    );
    assert_eq!(
        fs::read_dir(root.0.join("opt/orbit/tools/conn-server"))
            .unwrap()
            .count(),
        1,
        "only the live 1.0.0 folder exists"
    );
}

#[test]
fn missing_dependent_target_leaves_old_apt_package_installed() {
    let (fake, root) = (Fake::default(), root());
    fake.has("jq", "1.7");
    fake.offer("jq", &["1.8", "1.7"]);
    let apt = Apt {
        checks: &MissingTarget,
        ..apt(&fake, &root)
    };
    let error = write(
        &apt,
        Kind::Update,
        &with_processes(tool(
            json!({"package": "jq", "package_owned": true, "desired_version": "1.8"}),
        )),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.target_unavailable", "{error}");
    assert_eq!(fake.version("jq").as_deref(), Some("1.7"));
    assert_eq!(fake.installs(), 0, "apt.write never ran");
}

/// Runs a hook on the first process restart so tests can simulate post-switch failures.
struct HookChecks<F> {
    on_restart: F,
    healthy: bool,
    restarts: RefCell<u32>,
}

struct HookProcess<'a, F> {
    checks: &'a HookChecks<F>,
    name: String,
    reads: u32,
}

impl<F: Fn(u32)> Checked for HookProcess<'_, F> {
    fn label(&self) -> String {
        self.name.clone()
    }
    fn restart(&mut self) -> Result<(), String> {
        let mut count = self.checks.restarts.borrow_mut();
        *count += 1;
        let n = *count;
        drop(count);
        (self.checks.on_restart)(n);
        Ok(())
    }
    fn read(&mut self) -> Result<check::Run, String> {
        self.reads += 1;
        let start = if self.checks.healthy { 0 } else { self.reads };
        Ok(check::Run {
            up: true,
            start: start.to_string(),
        })
    }
    fn health(&mut self) -> Option<Result<(), String>> {
        None
    }
    fn health_within(&self) -> Duration {
        Duration::ZERO
    }
}

impl<F: Fn(u32)> Checks for HookChecks<F> {
    fn targets(&self, processes: &[Dependent]) -> Result<Vec<Box<dyn Checked + '_>>, ToolError> {
        Ok(processes
            .iter()
            .map(|p| {
                Box::new(HookProcess {
                    checks: self,
                    name: p.name.clone(),
                    reads: 0,
                }) as Box<dyn Checked + '_>
            })
            .collect())
    }
    fn wait(&self) -> &dyn Wait {
        &NoWait
    }
    fn timing(&self) -> Timing {
        Timing::DEFAULT
    }
}

#[test]
fn post_switch_release_folder_is_kept_when_link_cannot_revert() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let (fake, root) = (Fake::default(), root());
    let link = root.0.join("opt/orbit/tools/bin/conn-server");
    let bin = link.parent().unwrap().to_path_buf();
    let (old, old_sha) = tarball("1.0.0");
    *fake.tarball.borrow_mut() = Some(old);
    write(
        &apt(&fake, &root),
        Kind::Install,
        &release_tool("1.0.0", &old_sha, false),
        true,
    )
    .unwrap();

    // Freeze `bin/` read-only after the switch so switching back fails; the live 1.1.0 folder must stay.
    let bin_for_hook = bin.clone();
    let checks = HookChecks {
        on_restart: move |n| {
            if n == 1 {
                fs::set_permissions(&bin_for_hook, fs::Permissions::from_mode(0o555)).unwrap();
            }
        },
        healthy: false,
        restarts: RefCell::new(0),
    };
    let (new, new_sha) = tarball("1.1.0");
    *fake.tarball.borrow_mut() = Some(new);
    let apt = Apt {
        checks: &checks,
        ..apt(&fake, &root)
    };
    let error = write(
        &apt,
        Kind::Update,
        &with_processes(release_tool("1.1.0", &new_sha, true)),
        true,
    )
    .unwrap_err();
    // Restore permissions before assertions so cleanup always succeeds even if an assertion fails.
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(error.code, "tool.rollback_failed", "{error}");
    assert!(
        fs::read_to_string(&link).unwrap().contains("1.1.0"),
        "the live link is never left dangling when switching back fails"
    );
}

#[test]
fn post_write_apt_error_reverts_to_previous_version() {
    let (fake, root) = (Fake::default(), root());
    let pref = root.0.join("etc/apt/preferences.d/orbit-rex.pref");
    fake.has("rex", "1.7");
    fake.offer("rex", &["1.8", "1.7"]);
    // Turn the preference target into a directory after `apt.write` so the post-verify `apt.pin` fails.
    let pref_for_hook = pref.clone();
    let checks = HookChecks {
        on_restart: move |n| {
            if n == 1 {
                let _ = fs::remove_file(&pref_for_hook);
                fs::create_dir_all(&pref_for_hook).unwrap();
            }
        },
        healthy: true,
        restarts: RefCell::new(0),
    };
    let apt = Apt {
        checks: &checks,
        ..apt(&fake, &root)
    };
    let error = write(
        &apt,
        Kind::Update,
        &with_processes(tool(json!({
            "package": "rex",
            "package_owned": true,
            "desired_version": "1.8",
            "repository": repository_value(),
            "repository_packages": ["rex"],
        }))),
        true,
    )
    .unwrap_err();
    assert_eq!(error.code, "tool.repository_failed", "{error}");
    assert_eq!(
        fake.version("rex").as_deref(),
        Some("1.7"),
        "an error after apt.write reverts the upgrade to the previous version"
    );
    assert!(
        *checks.restarts.borrow() >= 4,
        "processes were restarted on 1.8 and again on reverted 1.7"
    );
}

#[test]
fn failed_repository_publish_removes_written_files_and_restores_previous_ones() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);

    // Unrelated repository files stay untouched on any failure.
    let other_sources = apt.sources("other");
    write_file(&other_sources, b"keep-me\n", 0o644).unwrap();

    // 1. Fresh add whose index refresh fails leaves no files behind.
    let mut broken_value = repository_value();
    broken_value["auth"] = json!({"login": "robot", "password": "secret"});
    let repo_v1: Repository = serde_json::from_value(broken_value.clone()).unwrap();
    *fake.key.borrow_mut() = Some(ARMORED.to_vec());
    *fake.update_fails.borrow_mut() = true;
    let error = apt.publish(&repo_v1, &["rex".into()]).unwrap_err();
    assert_eq!(error.code, "tool.repository_unavailable");
    for path in [
        apt.preferences_file("rex"),
        apt.keyring("rex"),
        apt.sources("rex"),
        apt.auth("rex"),
    ] {
        assert!(
            !path.exists(),
            "failed publish left {} behind",
            path.display()
        );
    }
    assert_eq!(read(other_sources.clone()), "keep-me\n");

    // 2. Successful publish establishes v1 on disk.
    *fake.update_fails.borrow_mut() = false;
    apt.publish(&repo_v1, &["rex".into()]).unwrap();
    let v1_pref = fs::read(apt.preferences_file("rex")).unwrap();
    let v1_gpg = fs::read(apt.keyring("rex")).unwrap();
    let v1_sources = fs::read(apt.sources("rex")).unwrap();
    let v1_auth = fs::read(apt.auth("rex")).unwrap();

    // 3. Re-publish with a new URI, key, pins and removed auth fails on refresh: v1 is restored verbatim.
    let mut v2_value = repository_value();
    v2_value["uris"] = json!(["https://broken.example.com/rex"]);
    v2_value["signing_key"]["fingerprint"] = json!(OLD_FP);
    let repo_v2: Repository = serde_json::from_value(v2_value).unwrap();
    *fake.key.borrow_mut() = Some(TWO_KEYS.to_vec());
    *fake.update_fails.borrow_mut() = true;
    let error = apt
        .publish(&repo_v2, &["rex".into(), "rex-extra".into()])
        .unwrap_err();
    assert_eq!(error.code, "tool.repository_unavailable");
    assert_eq!(fs::read(apt.preferences_file("rex")).unwrap(), v1_pref);
    assert_eq!(fs::read(apt.keyring("rex")).unwrap(), v1_gpg);
    assert_eq!(fs::read(apt.sources("rex")).unwrap(), v1_sources);
    assert_eq!(fs::read(apt.auth("rex")).unwrap(), v1_auth);
    assert_eq!(
        fs::metadata(apt.auth("rex")).unwrap().permissions().mode() & 0o777,
        0o600,
        "restored auth file keeps 0600 mode"
    );
}

#[test]
fn failed_repository_publish_in_converge_does_not_poison_unrelated_tools() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    *fake.key.borrow_mut() = Some(ARMORED.to_vec());
    // Any apt-get update fails while `orbit-rex.sources` exists on disk.
    *fake.broken_sources.borrow_mut() = Some(apt.sources("rex"));
    fake.offer("ripgrep", &["14.0"]);
    let (bytes, sha) = tarball("1.0.0");
    *fake.tarball.borrow_mut() = Some(bytes);

    let input: ConvergeInput = serde_json::from_value(json!({
        "repositories": [{"repository": repository_value(), "packages": ["rex"]}],
        "tools": [
            {"id": 1, "manager": "apt", "package": "rex", "repository": repository_value(), "repository_packages": ["rex"]},
            {"id": 2, "manager": "apt", "package": "ripgrep", "package_owned": true},
            {
                "id": 3,
                "manager": "release",
                "package": "conn-server",
                "desired_version": "1.0.0",
                "package_owned": false,
                "release": {
                    "url": "https://github.com/nckrtl/conn/releases/download/x.tar.gz",
                    "sha256": sha,
                    "source": "conn-server/conn-server",
                    "unit": "conn-server.service"
                }
            }
        ],
    }))
    .unwrap();
    let out = converge(&apt, &input).unwrap();
    assert_eq!(out["repositories"][0]["status"], "failed");
    assert_eq!(
        out["repositories"][0]["error_code"],
        "tool.repository_unavailable"
    );
    assert!(
        !apt.sources("rex").exists(),
        "failed repository was cleaned up before apt refresh"
    );
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(tools[0]["error_code"], "tool.repository_failed");
    assert_eq!(tools[1]["outcome"], "applied");
    assert_eq!(tools[1]["installed_version"], "14.0");
    assert_eq!(tools[2]["outcome"], "applied");
    assert_eq!(tools[2]["installed_version"], "1.0.0");
    assert_eq!(out["changed"], 2);
}

#[test]
fn apt_refresh_error_fails_only_apt_tools_that_need_it_never_release_or_unchanged() {
    let (fake, root) = (Fake::default(), root());
    let apt = apt(&fake, &root);
    *fake.update_fails.borrow_mut() = true;
    fake.has("jq", "1.7");
    fake.offer("ripgrep", &["14.0"]);
    fake.offer("fd-find", &["9.0"]);
    let (bytes, sha) = tarball("1.0.0");
    *fake.tarball.borrow_mut() = Some(bytes);

    let input: ConvergeInput = serde_json::from_value(json!({
        "tools": [
            {"id": 1, "manager": "apt", "package": "jq", "package_owned": true},
            {"id": 2, "manager": "apt", "package": "ripgrep", "package_owned": true},
            {"id": 3, "manager": "apt", "package": "fd-find", "package_owned": true},
            {
                "id": 4,
                "manager": "release",
                "package": "conn-server",
                "desired_version": "1.0.0",
                "package_owned": false,
                "release": {
                    "url": "https://github.com/nckrtl/conn/releases/download/x.tar.gz",
                    "sha256": sha,
                    "source": "conn-server/conn-server",
                    "unit": "conn-server.service"
                }
            }
        ],
    }))
    .unwrap();
    let out = converge(&apt, &input).unwrap();
    let tools = out["tools"].as_array().unwrap();
    assert_eq!(
        tools[0]["outcome"], "unchanged",
        "already-installed apt Tool needs no refresh"
    );
    assert_eq!(tools[1]["error_code"], "tool.apt_update_failed");
    assert_eq!(tools[2]["error_code"], "tool.apt_update_failed");
    assert_eq!(
        tools[3]["outcome"], "applied",
        "release Tool never fails on apt refresh"
    );
    assert_eq!(tools[3]["installed_version"], "1.0.0");
    assert_eq!(out["changed"], 1);
    assert_eq!(
        fake.ran("update"),
        1,
        "apt refresh ran once across both apt Tools that needed it"
    );
}
