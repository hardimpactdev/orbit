//! `crates/proto/src/action_codes.txt` names every error code in the sources of the agent.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// The crates whose errors can become an action's: the agent and what it is built from.
const CRATES: &[&str] = &[
    "agent",
    "agent-database",
    "agent-tools",
    "agent-vpn",
    "ai-forwarder",
    "atomic-file",
    "broker-handoff",
    "broker-inspect",
    "bulk",
    "caddy",
    "command",
    "core-yaml",
    "dns",
    "docker",
    "firewall",
    "git",
    "host",
    "http",
    "http1-server",
    "incus",
    "power",
    "proto",
    "proxy",
    "redact",
    "vpn-zone",
];
/// The last parts of texts that look like a code and name a file or a host.
const NO_CODES: &[&str] = &[
    "bundle", "com", "conf", "crt", "d", "db", "deb", "env", "git", "gz", "internal", "io", "js",
    "json", "key", "local", "lock", "lockb", "log", "md", "net", "nft", "nkey", "orbit", "org",
    "pem", "php", "pid", "plist", "rs", "service", "sh", "slice", "sock", "socket", "sql",
    "sqlite", "tar", "test", "timer", "tmp", "toml", "ts", "txt", "yaml", "yml", "zip",
];

fn sources(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.contains("test") {
            continue;
        }
        if path.is_dir() {
            sources(&path, found);
        } else if name.ends_with(".rs") {
            found.push(path);
        }
    }
}

#[test]
fn every_code_of_the_agent_is_known() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for name in CRATES {
        sources(&crates.join(name).join("src"), &mut files);
    }
    // The refusals of the message bus.
    sources(
        &crates.parent().unwrap().join("contracts/bus-proto/src"),
        &mut files,
    );
    assert!(files.len() > 100, "{}", files.len());
    // A whole text, or the start of one, as `format!("node.busy: {why}")` has it.
    let code = regex::Regex::new(r#""([a-z][a-z0-9_]*(?:\.[a-z0-9_-]+)+)(?:"|: )"#).unwrap();
    // The tests within a source file are at its end.
    let tests = regex::Regex::new(r"#\[cfg\(test\)\]\nmod \w+ \{").unwrap();
    // The phases of an Instance's action and a Schedule's, as `phases.run("clone", ..)`, and the steps an error names itself.
    let step =
        regex::Regex::new(r#"(?:\.run|with_step|in_phase|\bfailed)\(\s*"([a-z_-]+)""#).unwrap();
    let mut codes = BTreeSet::new();
    let mut unknown_steps = BTreeSet::new();
    for file in files {
        let phased = file.components().any(|part| {
            ["instance", "vmpal", "schedules"]
                .iter()
                .any(|name| part.as_os_str() == *name)
        });
        let text = std::fs::read_to_string(file).unwrap();
        let text = tests.split(&text).next().unwrap();
        for found in step.captures_iter(text).filter(|_| phased) {
            if !orbit_proto::is_action_step(&found[1]) {
                unknown_steps.insert(found[1].to_owned());
            }
        }
        for found in code.captures_iter(text) {
            let found = found[1].to_owned();
            if !NO_CODES.contains(&found.rsplit('.').next().unwrap()) {
                codes.insert(found);
            }
        }
    }
    for code in [
        "database.name_conflict",
        "instance.exec_timeout",
        "bus.service_failed",
        "operation.failed",
        "order.expired",
    ] {
        assert!(codes.contains(code), "{code}");
    }
    assert!(
        unknown_steps.is_empty(),
        "add {unknown_steps:?} to ACTION_STEPS"
    );
    let list = codes
        .into_iter()
        .map(|code| code + "\n")
        .collect::<String>();
    if std::env::var_os("ORBIT_WRITE_ACTION_CODES").is_some() {
        std::fs::write(crates.join("proto/src/action_codes.txt"), &list).unwrap();
        return;
    }
    let known: BTreeSet<_> = orbit_proto::ACTION_CODES.lines().collect();
    let missing: Vec<_> = list.lines().filter(|code| !known.contains(code)).collect();
    assert!(
        missing.is_empty(),
        "run this test with ORBIT_WRITE_ACTION_CODES=1 to add {missing:?}"
    );
}
