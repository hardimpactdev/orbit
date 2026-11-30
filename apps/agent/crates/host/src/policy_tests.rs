//! The Node's link policy: read only from a safe file, matched with its generic grammar, and refusing every destination when
//! it is missing or unsafe.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::guest_tests::{policy_file, POLICY};
use crate::policy::{admits, matches};
use crate::{Exit, System};

/// A system whose link policy is at `policy`, if anywhere, and whose root is the test's own user.
struct Policy {
    policy: Option<PathBuf>,
}

impl System for Policy {
    fn root(&self) -> &Path {
        Path::new("/")
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn run_clean(&self, _limit: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
        Err(format!("unexpected {argv:?}"))
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        Err(format!("no blob {sha256}"))
    }

    fn link_policy(&self) -> Option<&Path> {
        self.policy.as_deref()
    }

    fn root_ids(&self) -> (u32, u32) {
        (rustix::process::getuid().as_raw(), rustix::process::getgid().as_raw())
    }
}

fn at(path: &Path) -> Policy {
    Policy { policy: Some(path.to_owned()) }
}

#[test]
fn a_matching_destination_is_admitted_and_any_other_refused() {
    let file = policy_file(POLICY);
    let system = at(file.path());
    for path in [
        "/home/agent/.claude/CLAUDE.md",
        "/home/agent/.codex/AGENTS.md",
        "/home/agent/.claude/skills",
        "/home/agent/.agents/skills",
        "/etc/systemd/system/sockets.target.wants/mail.socket",
        "/etc/ssl/certs/root-ca.pem",
        "/etc/ssl/certs/5a8b3c1d.0",
        "/etc/ssl/certs/5a8b3c1d.12",
    ] {
        assert_eq!(admits(&system, path), Ok(true), "{path}");
    }
    for path in [
        "/root/.ssh/authorized_keys",
        "/home/agent/.githooks/pre-commit",
        "/home/agent/.claude/settings.json",
        "/home/other/.claude/CLAUDE.md",
        "/home/agent/.claude/CLAUDE.md/x",
        "/etc/systemd/system/sockets.target.wants/mail.service",
        "/etc/systemd/system/sockets.target.wants/.socket",
        "/etc/systemd/system/sockets.target.wants/a/b.socket",
        "/etc/ssl/certs/.pem",
        "/etc/ssl/certs/.hidden.pem",
        "/etc/ssl/certs/5A8B3C1D.0",
        "/etc/ssl/certs/5a8b3c1.0",
        "/etc/ssl/certs/5a8b3c1d.123",
        "/etc/ssl/certs/5a8b3c1d.",
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/ssl/certs/x/a.pem",
    ] {
        assert_eq!(admits(&system, path), Ok(false), "{path}");
    }
}

#[test]
fn the_leaf_patterns_match_one_or_more_bytes_and_sets_of_one_byte() {
    assert!(matches("/d/*.pem", "/d/a.pem"));
    assert!(matches("/d/*.pem", "/d/a.b.pem"));
    assert!(!matches("/d/*.pem", "/d/.pem"));
    assert!(!matches("/d/*", "/d/.hidden"));
    assert!(matches("/d/.*", "/d/.hidden"));
    assert!(matches("/d/[0-9a-f].[0-9]", "/d/c.7"));
    assert!(!matches("/d/[0-9a-f].[0-9]", "/d/g.7"));
    assert!(matches("/d/exact", "/d/exact"));
    assert!(!matches("/d/exact", "/d/exact2"));
    assert!(!matches("/d/*", "/d/e/f"));
    assert!(!matches("/d/*", "/other/f"));
}

/// A system whose root is another user than the test's.
struct Other(Policy);
impl System for Other {
    fn root(&self) -> &Path {
        self.0.root()
    }
    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.0.run(seconds, argv)
    }
    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.0.change(seconds, argv)
    }
    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.0.status(seconds, argv)
    }
    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        self.0.run_clean(limit, argv)
    }
    fn exec(&self, seconds: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<Exit, String> {
        self.0.exec(seconds, argv, stdin)
    }
    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.0.blob(sha256)
    }
    fn link_policy(&self) -> Option<&Path> {
        self.0.link_policy()
    }
    fn root_ids(&self) -> (u32, u32) {
        (u32::MAX - 1, u32::MAX - 1)
    }
}

#[test]
fn a_missing_or_unsafe_policy_admits_no_destination() {
    let wanted = "/etc/ssl/certs/root-ca.pem";
    // No policy at all, and a missing file.
    assert!(admits(&Policy { policy: None }, wanted).is_err());
    let dir = tempfile::tempdir().expect("a folder");
    assert!(admits(&at(&dir.path().join("missing")), wanted).is_err());
    // Writable by the group, or by others.
    for mode in [0o664, 0o646] {
        let file = policy_file(POLICY);
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(mode)).expect("mode");
        assert!(admits(&at(file.path()), wanted).is_err(), "{mode:o}");
    }
    // A link to a safe file, and a folder.
    let file = policy_file(POLICY);
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(file.path(), &link).expect("a link");
    assert!(admits(&at(&link), wanted).is_err());
    assert!(admits(&at(dir.path()), wanted).is_err());
    // Owned by another user than root: here root is someone else.
    assert!(admits(&Other(at(file.path())), wanted).is_err());
    // A line outside the grammar fails the whole file, the admitted lines in it included.
    for bad in ["relative/a.pem", "/etc/*/a.pem", "/etc/ssl/certs/[0-9", "/etc/ssl/certs/a?.pem", "/etc/../a.pem", "/etc/ssl/certs/"] {
        let file = policy_file(&format!("{POLICY}{bad}\n"));
        assert!(admits(&at(file.path()), wanted).is_err(), "{bad}");
    }
    // Larger than 64 KiB.
    let file = policy_file(&format!("{POLICY}{}", "# padding\n".repeat(7000)));
    assert!(admits(&at(file.path()), wanted).is_err());
}

/// The order's link is refused before any call when the policy is unsafe: nothing is made.
#[test]
fn file_ensure_link_at_refuses_every_destination_without_a_safe_policy() {
    let system = Policy { policy: None };
    let order = serde_json::json!({"state": "link", "at": {"instance": {"project": "copies", "name": "copy-1"}}, "path": "/etc/ssl/certs/a.pem", "target": "/x"});
    assert_eq!(crate::file_ensure(&system, &order).map_err(|failure| failure.code), Err("file.ensure_failed"));
    let file = policy_file("/etc/ssl/certs/b.pem\n");
    assert_eq!(crate::file_ensure(&at(file.path()), &order).map_err(|failure| failure.code), Err("host.input_invalid"));
}
