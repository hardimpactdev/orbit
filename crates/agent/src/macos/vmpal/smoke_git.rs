//! Opt-in task Git orders in a real VMPal clone: `ORBIT_TEST_VMPAL_GIT=1 cargo test -p orbit-agent smoke_git`.
//!
//! It clones the template (`ORBIT_TEST_VMPAL_TEMPLATE`, default `mac-base`; the template must meet the guest contract in
//! [`super::guest`], Conn Server and `/srv/workspace` included),
//! starts a repository there on branch `task`, then runs `instance.task_verify`, `instance.check`,
//! `instance.task_merge_base` (from a host-side repository standing in for GitHub, so no token is needed) and
//! `instance.task_export` (into memory instead of NATS), then `instance.task_sync` through the real `vmpal exec` and `vmpal cp`, and destroys the
//! clone. It runs as the current user, so it needs no root and no `primary_user`.

use std::cell::RefCell;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};

use super::export::{self, BundleSink};
use super::git::{self, Origin};
use super::guest::{GUEST_WORKSPACE, GuestVm, SCRIPT_TIMEOUT};
use super::route::{Routes, fake};
use super::system::SystemHost;
use super::{ModelFiles, check, create, destroy};

/// The private address a live clone's route listens on: `ORBIT_TEST_VMPAL_LISTEN`, else a private address of this host
/// standing in for the Orbit tunnel's. The routes admit only that address, and `port` is open on it, not on loopback.
pub(super) fn smoke_routes(port: u16) -> (Routes, String) {
    let listen = std::env::var("ORBIT_TEST_VMPAL_LISTEN")
        .ok()
        .and_then(|listen| listen.parse().ok())
        .or_else(|| fake::stand_in().map(|(_, listen)| listen))
        .expect("a private IPv4 address for the route: set ORBIT_TEST_VMPAL_LISTEN");
    fake::on_host(std::net::SocketAddrV4::new(listen, port));
    (fake::routes_for(listen), listen.to_string())
}

/// Model files for a live clone outside a node: a placeholder no forwarder admits, and the real Codex provider.
pub(super) fn smoke_model(_: u64, _: Option<&str>) -> Result<ModelFiles, String> {
    Ok(ModelFiles {
        env: zeroize::Zeroizing::new("ORBIT_SMOKE=1\n".into()),
        codex_config: orbit_ai_forwarder::codex_config(std::net::Ipv4Addr::new(192, 168, 64, 1)),
    })
}

const SETUP: &str = r#"
if [ ! -d .git ]; then
  /usr/bin/git init -q -b task
  echo first > version
  /usr/bin/git add -A
  /usr/bin/git -c user.name=Orbit -c user.email=smoke@orbit.test commit -qm first
fi
/usr/bin/git symbolic-ref --short HEAD
/usr/bin/git rev-parse HEAD
"#;

struct Destroy<'a>(u64, std::path::PathBuf, &'a Routes, &'a super::Links);

impl Drop for Destroy<'_> {
    fn drop(&mut self) {
        let _ = destroy(
            None,
            &self.1,
            self.2,
            self.3,
            &json!({"instance_id": self.0}),
        );
    }
}

#[derive(Default)]
struct Captured(RefCell<Vec<u8>>);

impl BundleSink for Captured {
    fn upload(&self, _: &str, bundle: &[u8]) -> Result<(), orbit_proto::ActionError> {
        *self.0.borrow_mut() = bundle.to_vec();
        Ok(())
    }
}

/// A host repository whose `main` stands in for the origin's default branch.
struct HostOrigin {
    repository: tempfile::TempDir,
    commit: String,
}

impl HostOrigin {
    fn git(repository: &Path, args: &[&str]) -> String {
        let out = Command::new("/usr/bin/git")
            .args(["-c", "user.name=Orbit", "-c", "user.email=smoke@orbit.test"])
            .args(args)
            .current_dir(repository)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    fn new() -> Self {
        let repository = tempfile::tempdir().expect("tempdir");
        let run = |args: &[&str]| Self::git(repository.path(), args);
        run(&["init", "-q", "-b", "main"]);
        std::fs::write(repository.path().join("origin"), "pinned").expect("write");
        run(&["add", "-A"]);
        run(&["commit", "-qm", "pinned"]);
        let commit = run(&["rev-parse", "HEAD"]);
        Self { repository, commit }
    }
}

impl Origin for HostOrigin {
    fn fetch(&self, _: u64, _: &str, _: &str, _: Option<&str>) -> Result<Option<String>, String> {
        Ok(Some(self.commit.clone()))
    }

    fn bundle_head(&self, instance_id: u64, branch: &str, file: &Path) -> Result<(), String> {
        self.bundle(instance_id, branch, "", file)
    }

    fn remove(&self, _: u64) {}

    fn bundle(&self, _: u64, branch: &str, _: &str, file: &Path) -> Result<(), String> {
        let out = Command::new("/usr/bin/git")
            .args(["bundle", "create", "--quiet"])
            .arg(file)
            .arg(format!("refs/heads/{branch}"))
            .current_dir(self.repository.path())
            .output()
            .map_err(|e| e.to_string())?;
        out.status
            .success()
            .then_some(())
            .ok_or_else(|| String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

#[test]
fn verify_check_merge_base_and_export_in_a_real_clone() {
    if std::env::var("ORBIT_TEST_VMPAL_GIT").as_deref() != Ok("1") {
        eprintln!("skipped: set ORBIT_TEST_VMPAL_GIT=1 to run against a real VMPal");
        return;
    }
    let template = std::env::var("ORBIT_TEST_VMPAL_TEMPLATE").unwrap_or_else(|_| "mac-base".into());
    let port: u16 = std::env::var("ORBIT_TEST_VMPAL_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(48374);
    let instance_id = 9_100_000_000 + u64::from(std::process::id());
    let state = tempfile::tempdir().expect("state dir");
    let (routes, listen) = smoke_routes(port);
    let links = super::Links::in_dir(&state.path().join("vm-link"));
    create(
        None,
        state.path(),
        &routes,
        &links,
        &smoke_model,
        &json!({
            "instance_id": instance_id,
            "vm_template": {"name": template},
            "conn": {"listen": listen, "port": port, "title": "Smoke"},
        }),
    )
    .expect("create the clone");
    let _destroy = Destroy(instance_id, state.path().to_path_buf(), &routes, &links);
    let host = SystemHost::new(None);
    let guest = GuestVm::new(&host, instance_id);

    let setup = guest.bash(SETUP, &[], SCRIPT_TIMEOUT).expect("setup runs");
    assert!(
        setup.success,
        "the template needs {GUEST_WORKSPACE}: {}",
        setup.stderr
    );
    let mut lines = setup.stdout.lines();
    let (branch, commit) = (lines.next().expect("branch"), lines.next().expect("commit"));
    let checkout = |extra: Value| {
        let mut order = json!({"instance_id": instance_id, "branch": branch, "commit": commit});
        order
            .as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        order
    };

    git::verify(&host, &checkout(json!({}))).expect("verify");
    let drifted = git::verify(
        &host,
        &json!({"instance_id": instance_id, "branch": branch, "commit": "0".repeat(40)}),
    )
    .expect_err("drift");
    assert_eq!(drifted.code(), "tasks.head_drift");

    let checked = check::run(
        &host,
        &json!({
            "instance_id": instance_id,
            "candidate_commit": commit,
            "application": GUEST_WORKSPACE,
            "command": "cat version; exit 4",
        }),
    )
    .expect("check");
    assert_eq!(checked["exit_code"], 4, "{checked}");
    assert!(
        checked["output"]
            .as_str()
            .expect("output")
            .contains("first"),
        "{checked}"
    );

    let origin = HostOrigin::new();
    git::merge_base(
        &host,
        &origin,
        None,
        &checkout(json!({
            "base": origin.commit,
            "base_branch": "main",
            "starting_commit": commit,
            "repository_url": "https://github.com/acme/shop.git",
            "source_token": "ghs_smoke",
        })),
    )
    .expect("merge base");
    let tracking = guest
        .bash(
            r#"orbit_git rev-parse --verify refs/remotes/origin/main^{commit}"#,
            &[],
            SCRIPT_TIMEOUT,
        )
        .expect("rev-parse runs");
    assert_eq!(tracking.stdout.trim(), origin.commit, "{}", tracking.stderr);

    let sink = Captured::default();
    export::run(
        &host,
        None,
        &sink,
        &checkout(json!({
            "object": "6f1c3a52-0c1e-4f8e-9a57-2d1a0b1f7a10",
            "base": "b".repeat(40),
        })),
    )
    .expect("export");
    let (heads, _) = orbit_git::bundle_header(&sink.0.borrow()).expect("header");
    assert!(
        heads
            .iter()
            .any(|h| h.reference == format!("refs/heads/{branch}") && h.commit == commit),
        "{heads:?}"
    );
    // Advance the exported branch on the host. The guest still has the original delivery.
    let mut origin = origin;
    let repo = origin.repository.path();
    let bundle = state.path().join("delivery.bundle");
    std::fs::write(&bundle, &*sink.0.borrow()).expect("write delivery");
    HostOrigin::git(repo, &["fetch", bundle.to_str().expect("utf8"), branch]);
    HostOrigin::git(repo, &["checkout", "-qb", branch, "FETCH_HEAD"]);
    HostOrigin::git(repo, &["cherry-pick", "main"]);
    origin.commit = HostOrigin::git(repo, &["rev-parse", "HEAD"]);
    let order = checkout(json!({
        "published": origin.commit,
        "starting_commit": commit,
        "repository_url": "https://github.com/acme/shop.git",
        "source_token": "ghs_smoke",
    }));
    for _ in 0..2 {
        git::sync_head(&host, &origin, None, &order).expect("sync published head");
    }
    git::verify(&host, &checkout(json!({"commit":origin.commit}))).expect("verify synced head");
    let file = guest
        .bash("cat origin", &[], SCRIPT_TIMEOUT)
        .expect("read new file");
    assert_eq!(file.stdout, "pinned");
    // The guest holds no leftover bundle in its home.
    let leftovers = guest
        .bash(
            r#"ls "$(cd ~ && pwd)" | /usr/bin/grep -c '^orbit-.*\.bundle$' || :"#,
            &[],
            SCRIPT_TIMEOUT,
        )
        .expect("ls runs");
    assert_eq!(leftovers.stdout.trim(), "0");
}
