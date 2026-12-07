//! Unit tests for [`crate::apt`], ported from `apps/agent/crates/host/src/tests/conditional.rs`
//! and `apps/agent/crates/host/src/tests.rs` on `feat/gateway-rust-migration`, plus `openat2`
//! symlink-rejection tests for sources, keyrings and preferences reads.

use std::cell::RefCell;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use serde_json::json;

use super::*;

struct Fake {
    root: tempfile::TempDir,
    answers: RefCell<Vec<(&'static str, String)>>,
    fail: RefCell<Vec<&'static str>>,
    fail_detail: RefCell<Option<String>>,
    ran: RefCell<Vec<Vec<String>>>,
}

impl Fake {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("tempdir"),
            answers: RefCell::new(Vec::new()),
            fail: RefCell::new(Vec::new()),
            fail_detail: RefCell::new(None),
            ran: RefCell::new(Vec::new()),
        }
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let full = self.path(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(full, bytes).expect("write file");
    }

    fn ran(&self, program: &str) -> usize {
        self.ran
            .borrow()
            .iter()
            .filter(|argv| argv.iter().any(|arg| arg == program))
            .count()
    }

    fn answer(&self, argv: &[String]) -> Result<String, String> {
        self.ran.borrow_mut().push(argv.to_vec());
        for program in self.fail.borrow().iter() {
            if argv.iter().any(|arg| arg == program) {
                return Err(self
                    .fail_detail
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| "failed".to_owned()));
            }
        }
        let mut answers = self.answers.borrow_mut();
        if let Some(index) = answers
            .iter()
            .position(|(program, _)| argv.iter().any(|arg| arg == program))
        {
            return Ok(answers.remove(index).1);
        }
        Ok(String::new())
    }
}

impl System for Fake {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
        Err("unused".to_owned())
    }

    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        self.answer(argv)
    }

    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        self.answer(argv)
    }
}

#[test]
fn apt_resolves_and_simulates_exact_versions_and_reports_dependencies() {
    let system = Fake::new();
    system.answers.replace(vec![
        (
            "/usr/bin/apt-cache",
            "example:\n  Installed: (none)\n  Candidate: 2:1.0~rc1-1\n".to_owned(),
        ),
        (
            "/usr/bin/apt-get",
            "Inst example (2:1.0~rc1-1 stable [amd64])\nInst dependency:amd64 [1.0] (2.0 stable [amd64])\nRemv conflicting [3.0]\nConf example (2:1.0~rc1-1 stable [amd64])\n".to_owned(),
        ),
    ]);
    let result =
        apt_plan(&system, &json!({"state": "present", "package": "example"})).expect("plan");
    assert_eq!(
        serde_json::to_value(result).expect("json"),
        json!({
            "candidate": "2:1.0~rc1-1",
            "install": [{"package": "example", "version": "2:1.0~rc1-1"}, {"package": "dependency:amd64", "version": "2.0"}],
            "remove": ["conflicting"]
        })
    );
    assert_eq!(
        system.ran.borrow()[1].last().expect("pin"),
        "example=2:1.0~rc1-1"
    );
    assert!(
        system.ran.borrow()[1].iter().any(|arg| arg == "--simulate"),
        "planning is read-only"
    );
    system.answers.replace(vec![(
        "/usr/bin/apt-get",
        "Remv reverse-dependency [2]\nRemv example [1]\n".to_owned(),
    )]);
    let result =
        apt_plan(&system, &json!({"state": "absent", "package": "example"})).expect("remove plan");
    assert_eq!(
        serde_json::to_value(result).expect("json"),
        json!({
            "candidate": null, "install": [], "remove": ["reverse-dependency", "example"]
        })
    );
    assert_eq!(
        system.ran.borrow()[2].last().expect("operand"),
        "?exact-name(example)"
    );
}

#[test]
fn apt_checks_archive_pins_and_redacts_command_failures() {
    let system = Fake::new();
    system.answers.replace(vec![
        (
            "/usr/bin/apt-cache",
            "example | 2:1.0-1 | https://example.invalid stable/main\n".to_owned(),
        ),
        (
            "/usr/bin/apt-get",
            "Inst example (2:1.0-1 stable [amd64])\n".to_owned(),
        ),
    ]);
    let result = apt_plan(
        &system,
        &json!({"state": "present", "package": "example", "version": "2:1.0-1"}),
    )
    .expect("exact");
    assert_eq!(result.candidate.as_deref(), Some("2:1.0-1"));
    let result = apt_plan(
        &system,
        &json!({"state": "present", "package": "example", "version": "1.0-1"}),
    )
    .expect("missing");
    assert_eq!(
        serde_json::to_value(result).expect("json"),
        json!({"candidate": null, "install": [], "remove": []})
    );
    assert_eq!(system.ran("/usr/bin/apt-get"), 1);
    system.fail.replace(vec!["/usr/bin/apt-get"]);
    system
        .fail_detail
        .replace(Some("private source diagnostic".to_owned()));
    let failure = apt_manager_version(&system, &json!({})).expect_err("failed tool");
    assert_eq!(failure.detail, "APT version read failed");
}

#[test]
fn apt_refresh_only_reads_the_named_system_source_and_disables_list_cleanup() {
    let system = Fake::new();
    let path = "/etc/apt/sources.list.d/debian.sources";
    system.write(path, b"source");
    assert_eq!(
        apt_index_refresh(&system, &json!({"source_list": path})).expect("refresh"),
        1
    );
    assert_eq!(
        system.ran.borrow()[0],
        [
            "/usr/bin/env",
            "LC_ALL=C",
            "DEBIAN_FRONTEND=noninteractive",
            "/usr/bin/apt-get",
            "-o",
            "Dir::Etc::sourcelist=/etc/apt/sources.list.d/debian.sources",
            "-o",
            "Dir::Etc::sourceparts=-",
            "-o",
            "APT::Get::List-Cleanup=false",
            "update",
            "--error-on=any",
        ]
    );
    symlink(system.path(path), system.path("/etc/apt/sources.list")).expect("source link");
    for input in [
        json!({"source_list": "/tmp/source.list"}),
        json!({"source_list": "/etc/apt/sources.list"}),
        json!({"source_list": "/etc/apt/sources.list.d/missing.sources"}),
        json!({"source_list": path, "args": ["--allow-insecure-repositories"]}),
    ] {
        assert!(
            apt_index_refresh(&system, &input).is_err(),
            "input {input} must be refused"
        );
    }
    assert_eq!(system.ran("/usr/bin/apt-get"), 1);
}

#[test]
fn apt_manager_version_uses_only_the_banner_line() {
    let system = Fake::new();
    system.answers.replace(vec![(
        "/usr/bin/apt-get",
        "apt 2.6.1 (amd64)\nSupported modules:\n".to_owned(),
    )]);
    let version = apt_manager_version(&system, &json!({})).expect("banner");
    assert_eq!(version.version, "apt 2.6.1 (amd64)");
    assert_eq!(
        system.ran.borrow()[0].last().expect("argument"),
        "--version"
    );
}

#[test]
fn apt_file_reads_refuse_symlinks_and_paths_outside_apt_dirs() {
    let system = Fake::new();
    let keyring = "/etc/apt/keyrings/orbit-rex.gpg";
    let pref = "/etc/apt/preferences.d/orbit-rex.pref";
    let sources = "/etc/apt/sources.list.d/orbit-rex.sources";
    assert!(!apt_file_present(&system, keyring).expect("missing keyring"));
    assert_eq!(apt_file_read(&system, pref).expect("missing pref"), None);

    system.write(keyring, b"KEYBYTES");
    system.write(pref, b"Package: *\nPin-Priority: 1\n");
    system.write(sources, b"Types: deb\n");
    assert!(apt_file_present(&system, keyring).expect("present keyring"));
    assert_eq!(
        apt_file_read(&system, pref).expect("read pref").as_deref(),
        Some(&b"Package: *\nPin-Priority: 1\n"[..])
    );

    // Symlink at the file itself is refused by openat2(NO_SYMLINKS).
    let link_pref = "/etc/apt/preferences.d/orbit-link.pref";
    symlink(system.path(pref), system.path(link_pref)).expect("symlink pref");
    assert_eq!(
        apt_file_present(&system, link_pref).unwrap_err().code,
        "apt.file_invalid"
    );
    assert_eq!(
        apt_file_read(&system, link_pref).unwrap_err().code,
        "apt.file_invalid"
    );

    // Symlink in a source file is also refused by apt_candidate.
    let link_sources = "/etc/apt/sources.list.d/orbit-link.sources";
    symlink(system.path(sources), system.path(link_sources)).expect("symlink sources");
    assert_eq!(
        apt_candidate(
            &system,
            "jq",
            None,
            AptCandidateSource::SourceList(link_sources),
        )
        .unwrap_err()
        .code,
        "apt.plan_failed"
    );
    assert_eq!(
        apt_candidate(
            &system,
            "jq",
            None,
            AptCandidateSource::SourceList("/etc/apt/sources.list.d/missing.sources"),
        )
        .unwrap_err()
        .code,
        "apt.source_missing"
    );

    // Paths outside APT directories are rejected.
    for bad in [
        "/etc/passwd",
        "/etc/apt/keyrings/../passwd",
        "/etc/apt/preferences.d/foo.txt",
        "/etc/apt/keyrings/.hidden.gpg",
    ] {
        assert_eq!(
            apt_file_present(&system, bad).unwrap_err().code,
            "host.input_invalid",
            "{bad}"
        );
    }
}

#[test]
fn apt_candidate_parses_policy_and_madison_edge_cases() {
    let system = Fake::new();
    system.answers.replace(vec![
        (
            "/usr/bin/apt-cache",
            "ripgrep:\n  Installed: (none)\n  Candidate: 14.1.1-1\n  Version table:\n".to_owned(),
        ),
        (
            "/usr/bin/apt-cache",
            "x:\n  Candidate: (none)\n".to_owned(),
        ),
        (
            "/usr/bin/apt-cache",
            "  Candidate: 1\n  Candidate: 2\n".to_owned(),
        ),
        (
            "/usr/bin/apt-cache",
            "   jq | 1.7.1-3build1 | http://archive.ubuntu.com/ubuntu resolute/main amd64 Packages\n   jq | 1.7.1-3 |\n".to_owned(),
        ),
        (
            "/usr/bin/apt-cache",
            "   jq | 1.7.1-3build1 | http://archive.ubuntu.com/ubuntu resolute/main amd64 Packages\n   jq | 1.7.1-3 |\n".to_owned(),
        ),
    ]);
    assert_eq!(
        apt_candidate(&system, "ripgrep", None, AptCandidateSource::All).expect("candidate"),
        Some("14.1.1-1".to_owned())
    );
    assert_eq!(
        apt_candidate(&system, "ripgrep", None, AptCandidateSource::All).expect("none"),
        None
    );
    assert_eq!(
        apt_candidate(&system, "ripgrep", None, AptCandidateSource::All)
            .unwrap_err()
            .code,
        "apt.plan_failed"
    );
    assert_eq!(
        apt_candidate(
            &system,
            "jq",
            Some("1.7.1-3build1"),
            AptCandidateSource::All
        )
        .expect("madison listed"),
        Some("1.7.1-3build1".to_owned())
    );
    assert_eq!(
        apt_candidate(&system, "jq", Some("1.7.1-3"), AptCandidateSource::All)
            .expect("empty archive ignored"),
        None
    );
}
