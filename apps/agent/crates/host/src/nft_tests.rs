//! `nft.table.ensure` and `nft.counter.read`. A real `nft` runs in a disposable network namespace.
//! Without `nft`, a fake on `PATH` records the arguments and refuses a string from the order.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use super::{nft_counter_read, nft_table_ensure, Counter, Counters};

const FAKE: &str = r#"#!/bin/sh
log=${NFT_LOG:?}
stdin=${NFT_STDIN:?}
printf '%s\n' "$@" >> "$log"
cat > "$stdin"
for arg in "$@"; do
  case "$arg" in
    -j|--check|--file|-|list|tables|table|delete|inet) ;;
    [A-Za-z_]*)
      case "$arg" in
        *[!A-Za-z0-9_]*) echo refused >&2; exit 97 ;;
      esac
      ;;
    *) echo refused >&2; exit 97 ;;
  esac
done
if grep -q 'flush ruleset' "$stdin"; then
  echo refused >&2
  exit 97
fi
if [ "${1:-}" = "-j" ] && [ "${2:-}" = "list" ] && [ "${3:-}" = "tables" ]; then
  printf '%s\n' '{"nftables":[{"metainfo":{"version":"0","release_name":"fake","json_schema_version":1}}]}'
fi
exit 0
"#;

#[test]
fn invalid_input_does_not_run_nft() {
    let quiet = Quiet::new();
    for input in [
        json!([]),
        json!({"family": "inet", "table": "relay", "state": "present", "script": "flush ruleset", "chains": []}),
        json!({"family": "ip", "table": "relay", "state": "absent"}),
        json!({"family": "inet", "table": "flush", "state": "absent"}),
        json!({"family": "inet", "table": "bad name", "state": "absent"}),
        json!({"family": "inet", "table": "relay", "state": "later"}),
        json!({"family": "inet", "table": "relay", "state": "absent", "chains": []}),
        json!({"family": "inet", "table": "relay", "state": "absent", "sets": []}),
        json!({"family": "inet", "table": "relay", "state": "present"}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": null}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"match": [{"ip": {"daddr": {"address": "10.1.2.3/8"}}}], "statement": "drop"}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "sets": [{"name": "nets", "type": "ipv4_addr", "elements": ["10.1.2.3/8"]}], "chains": []}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"statement": {"jump": "gone"}}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input"}, {"name": "input"}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"match": [{"iifname": {"op": "==", "name": "*"}}], "statement": "drop"}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"match": [{"meta": {"skuid": {"op": "==", "user": "Root"}}}], "statement": "drop"}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"match": [{"tcp": {"dport": 70000}}], "statement": "drop"}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"statement": "accept"}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"match": [{"ip": {"daddr": {"address": "10.0.0.1", "set": "nets"}}}], "statement": "drop"}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"match": [{"meta": {}}], "statement": "drop"}]}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "type": "nat", "hook": "prerouting", "priority": {"base": "filter", "offset": 0}, "policy": "accept"}]}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "type": "filter", "hook": "input", "priority": {"base": "filter", "offset": 101}, "policy": "accept"}]}),
    ] {
        let failure = nft_table_ensure(&quiet, &input).expect_err("invalid");
        assert_eq!(
            failure.code, "host.input_invalid",
            "{input} {}",
            failure.detail
        );
        assert!(
            quiet.calls.borrow().is_empty(),
            "{input} ran {:?}",
            quiet.calls.borrow()
        );
    }
    let failure = nft_table_ensure(
        &quiet,
        &rule(&json!({"meta": {"skuid": {"op": "==", "user": "no_such_user_zz"}}})),
    )
    .expect_err("unknown user");
    assert_eq!(failure.code, "nft.user_unknown", "{}", failure.detail);
    assert!(
        quiet
            .calls
            .borrow()
            .iter()
            .all(|argv| argv.first().map(String::as_str) != Some("nft")),
        "nft ran"
    );
}

#[test]
fn a_fake_nft_records_arguments_and_refuses_an_order_string() {
    let dir = tempfile::tempdir().expect("dir");
    let program = fake_at(dir.path());
    let log = dir.path().join("log");
    let stdin = dir.path().join("stdin");
    let refused = Command::new(&program)
        .env("NFT_LOG", &log)
        .env("NFT_STDIN", &stdin)
        .arg("flush ruleset")
        .output()
        .expect("fake");
    assert!(!refused.status.success(), "the fake ran an order string");
    assert!(
        fs::read_to_string(&log)
            .expect("log")
            .contains("flush ruleset"),
        "the fake did not record the argument"
    );
    let listed = Command::new(&program)
        .env("NFT_LOG", &log)
        .env("NFT_STDIN", &stdin)
        .args(["-j", "list", "tables"])
        .output()
        .expect("fake");
    assert!(
        listed.status.success(),
        "{}",
        String::from_utf8_lossy(&listed.stderr)
    );
    assert!(
        listed.stdout.starts_with(b"{\"nftables\":"),
        "the fake did not answer the list"
    );
}

#[test]
fn repeat_deletion_invalid_input_and_neighbor() {
    let Some(program) = nft_binary() else {
        fake_boundary();
        return;
    };
    let Some(lab) = Net::open(&program) else {
        // This runner cannot make a network namespace. The fake still refuses an order string.
        fake_boundary();
        return;
    };
    let neighbor_before = lab.install_neighbor();
    let neighbor = present_then_reject(&lab);
    remove_both(&lab, &neighbor, &neighbor_before);
}

#[test]
fn a_dormant_table_with_matching_rules_is_replaced() {
    let input = json!({
        "family": "inet",
        "table": "relay",
        "state": "present",
        "chains": [{
            "name": "input",
            "type": "filter",
            "hook": "input",
            "priority": {"base": "filter", "offset": 0},
            "policy": "drop",
            "rules": [{"counter": true, "statement": "drop"}]
        }]
    });
    let active = Listed::new(ruled(None), ruled(None));
    assert_eq!(nft_table_ensure(&active, &input).expect("active"), 0);
    assert!(
        !active.loaded_file(),
        "a table with no flags was loaded: {:?}",
        active.calls.borrow()
    );

    let dormant = Listed::new(ruled(Some("dormant")), ruled(None));
    assert_eq!(
        nft_table_ensure(&dormant, &input).expect("dormant"),
        1,
        "a dormant table was accepted as a no-op"
    );
    assert!(
        dormant.loaded_file(),
        "a dormant table was not replaced: {:?}",
        dormant.calls.borrow()
    );
}

#[test]
fn named_counter_references_keep_anonymous_counters() {
    let listed = Listed::new(mixed_counters(), mixed_counters());
    let read = nft_counter_read(&listed, &json!({"family": "inet", "table": "relay"}))
        .unwrap_or_else(|failure| panic!("{} {}", failure.code, failure.detail));
    assert_eq!(
        read,
        Counters {
            counters: vec![
                Counter {
                    chain: "input".to_owned(),
                    rule: 1,
                    packets: 4,
                    bytes: 8
                },
                Counter {
                    chain: "forward".to_owned(),
                    rule: 0,
                    packets: 1,
                    bytes: 2
                },
            ]
        }
    );
}

fn present_then_reject(lab: &Net) -> Value {
    let first = forwarder(8319);
    apply(lab, &first, 1);
    let handle = lab.handle("relay");
    let script = lab.last_script();
    assert!(script.contains("delete table inet relay\n"), "{script}");
    assert!(script.contains("reject with tcp reset\n"), "{script}");
    assert!(!script.contains("flush ruleset"), "{script}");
    assert!(
        lab.calls
            .borrow()
            .iter()
            .all(|(argv, _)| argv.iter().all(|arg| !arg.contains("flush ruleset"))),
        "an order string was an argument"
    );
    lab.mark();
    apply(lab, &first, 0);
    assert_eq!(lab.handle("relay"), handle, "a repeat replaced the table");
    assert!(
        lab.since()
            .iter()
            .all(|(argv, _)| !argv.iter().any(|arg| arg == "--file")),
        "a repeat loaded the table"
    );
    let counters = nft_counter_read(lab, &json!({"family": "inet", "table": "relay"}))
        .unwrap_or_else(|failure| panic!("{} {}", failure.code, failure.detail));
    assert!(counters
        .counters
        .iter()
        .any(|counter| counter.chain == "input" && counter.rule == 0 && counter.packets == 0));
    assert!(
        counters
            .counters
            .iter()
            .all(|counter| counter.chain != "watch"),
        "the read included the neighbor"
    );
    apply(lab, &forwarder(8320), 1);
    assert_ne!(lab.handle("relay"), handle, "a change left the old table");
    let before = lab.snapshot("relay");
    let neighbor = lab.snapshot("neighbor");
    for input in [
        json!({"family": "inet", "table": "relay", "state": "present", "script": "flush ruleset", "chains": []}),
        json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"statement": {"jump": "gone"}}]}]}),
    ] {
        let failure = nft_table_ensure(lab, &input).expect_err("invalid");
        assert_eq!(failure.code, "host.input_invalid", "{}", failure.detail);
        assert_eq!(
            lab.snapshot("relay"),
            before,
            "invalid input changed the table"
        );
        assert_eq!(
            lab.snapshot("neighbor"),
            neighbor,
            "invalid input changed the neighbor"
        );
    }
    let failure = nft_table_ensure(
        lab,
        &rule(&json!({"meta": {"skuid": {"op": "==", "user": "no_such_user_zz"}}})),
    )
    .expect_err("unknown");
    assert_eq!(failure.code, "nft.user_unknown");
    assert_eq!(lab.snapshot("relay"), before);
    assert_eq!(lab.snapshot("neighbor"), neighbor);
    neighbor
}

fn remove_both(lab: &Net, neighbor: &Value, neighbor_before: &Value) {
    apply(lab, &egress(), 1);
    apply(lab, &egress(), 0);
    assert_eq!(
        &lab.snapshot("neighbor"),
        neighbor,
        "egress changed the neighbor"
    );
    apply(
        lab,
        &json!({"family": "inet", "table": "egress", "state": "absent"}),
        1,
    );
    apply(
        lab,
        &json!({"family": "inet", "table": "egress", "state": "absent"}),
        0,
    );
    apply(
        lab,
        &json!({"family": "inet", "table": "relay", "state": "absent"}),
        1,
    );
    apply(
        lab,
        &json!({"family": "inet", "table": "relay", "state": "absent"}),
        0,
    );
    assert!(
        lab.missing("relay") && lab.missing("egress"),
        "absent left a table"
    );
    assert_eq!(
        &lab.snapshot("neighbor"),
        neighbor_before,
        "deletion changed the neighbor"
    );
    let elsewhere =
        nft_counter_read(lab, &json!({"family": "inet", "table": "relay"})).expect_err("gone");
    assert_eq!(elsewhere.code, "nft.table_absent");
    let neighbor_counters = nft_counter_read(lab, &json!({"family": "inet", "table": "neighbor"}))
        .unwrap_or_else(|failure| panic!("{} {}", failure.code, failure.detail));
    assert!(neighbor_counters
        .counters
        .iter()
        .any(|counter| counter.chain == "watch"));
}

fn fake_boundary() {
    let dir = tempfile::tempdir().expect("dir");
    let program = fake_at(dir.path());
    let fake = Fake {
        root: tempfile::tempdir().expect("root"),
        program,
        log: dir.path().join("log"),
        stdin: dir.path().join("stdin"),
        calls: RefCell::new(Vec::new()),
    };
    let failure = nft_table_ensure(&fake, &json!({"family": "inet", "table": "relay", "state": "present", "script": "flush ruleset", "chains": []})).expect_err("invalid");
    assert_eq!(failure.code, "host.input_invalid");
    assert!(fake.calls.borrow().is_empty(), "invalid input ran nft");
    let outcome = nft_table_ensure(&fake, &forwarder(8319));
    assert!(
        outcome
            .as_ref()
            .is_err_and(|failure| failure.code == "nft.ensure_failed")
            || outcome.is_ok(),
        "{outcome:?}"
    );
    let calls = fake.calls.borrow();
    assert!(calls
        .iter()
        .any(|(argv, stdin)| argv.iter().any(|arg| arg == "--file")
            && String::from_utf8_lossy(stdin).contains("delete table inet relay")
            && !String::from_utf8_lossy(stdin).contains("flush ruleset")));
    assert!(
        calls
            .iter()
            .all(|(argv, _)| argv.iter().all(|argument| safe_argument(argument))),
        "an order string reached nft: {calls:?}"
    );
}

fn apply(net: &Net, input: &Value, changes: u32) {
    match nft_table_ensure(net, input) {
        Ok(actual) => assert_eq!(actual, changes, "script:\n{}", net.last_script()),
        Err(failure) => panic!("{} {}\n{}", failure.code, failure.detail, net.last_script()),
    }
}

fn forwarder(port: u64) -> Value {
    json!({
        "family": "inet",
        "table": "relay",
        "state": "present",
        "chains": [{
            "name": "input",
            "type": "filter",
            "hook": "input",
            "priority": {"base": "filter", "offset": -10},
            "policy": "accept",
            "rules": [{
                "match": [
                    {"ip": {"daddr": {"address": "10.1.0.1"}}},
                    {"tcp": {"dport": port}},
                    {"iifname": {"op": "!=", "name": "br0"}}
                ],
                "counter": true,
                "statement": {"reject": "tcp reset"}
            }]
        }, {
            "name": "forward",
            "type": "filter",
            "hook": "forward",
            "priority": {"base": "filter", "offset": -10},
            "policy": "accept",
            "rules": [{
                "match": [
                    {"ip": {"daddr": {"address": "10.44.0.3"}}},
                    {"tcp": {"dport": 8318}}
                ],
                "counter": true,
                "statement": "drop"
            }]
        }, {
            "name": "output",
            "type": "filter",
            "hook": "output",
            "priority": {"base": "filter", "offset": -10},
            "policy": "accept",
            "rules": [{
                "match": [
                    {"ip": {"daddr": {"address": "10.44.0.3"}}},
                    {"tcp": {"dport": 8318}},
                    {"meta": {"skuid": {"op": "!=", "user": "root"}}}
                ],
                "counter": true,
                "statement": {"reject": "tcp reset"}
            }]
        }]
    })
}

fn egress() -> Value {
    json!({
        "family": "inet",
        "table": "egress",
        "state": "present",
        "sets": [{
            "name": "private_v4",
            "type": "ipv4_addr",
            "interval": true,
            "elements": ["10.0.0.0/8", "192.168.0.0/16", "127.0.0.0/8"]
        }],
        "chains": [{
            "name": "input",
            "type": "filter",
            "hook": "input",
            "priority": {"base": "filter", "offset": -10},
            "policy": "accept",
            "rules": [{
                "match": [
                    {"ip": {"daddr": {"address": "10.253.0.1"}}},
                    {"tcp": {"dport": 3128}},
                    {"iifname": {"op": "!=", "name": "br0"}}
                ],
                "counter": true,
                "statement": {"reject": "tcp reset"}
            }]
        }, {
            "name": "output",
            "type": "filter",
            "hook": "output",
            "priority": {"base": "filter", "offset": -10},
            "policy": "accept",
            "rules": [{
                "match": [{"meta": {"skuid": {"op": "==", "user": "root"}}}],
                "statement": {"jump": "proxy_out"}
            }]
        }, {
            "name": "proxy_out",
            "rules": [
                {"match": [{"ct": {"state": {"op": "!=", "value": "new"}}}], "statement": "return"},
                {"match": [
                    {"ip": {"daddr": {"address": "127.0.0.53"}}},
                    {"meta": {"l4proto": ["udp", "tcp"]}},
                    {"th": {"dport": 53}}
                ], "statement": "return"},
                {"match": [{"fib": {"daddr": "local"}}], "counter": true, "statement": {"reject": "plain"}},
                {"match": [{"oifname": {"op": "==", "name": "wg0"}}], "counter": true, "statement": {"reject": "plain"}},
                {"match": [{"ip": {"daddr": {"set": "private_v4"}}}], "counter": true, "statement": {"reject": "plain"}},
                {"match": [{"meta": {"nfproto": "ipv6"}}], "counter": true, "statement": {"reject": "plain"}}
            ]
        }]
    })
}

fn rule(one: &Value) -> Value {
    json!({"family": "inet", "table": "relay", "state": "present", "chains": [{"name": "input", "rules": [{"match": [one], "statement": "drop"}]}]})
}

fn safe_argument(argument: &str) -> bool {
    matches!(
        argument,
        "nft" | "-j" | "--check" | "--file" | "-" | "list" | "tables" | "table" | "delete" | "inet"
    ) || argument
        .chars()
        .all(|char| char.is_ascii_alphanumeric() || char == '_')
}

fn nft_binary() -> Option<PathBuf> {
    ["/usr/sbin/nft", "/usr/bin/nft"]
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .or_else(|| {
            std::env::var_os("PATH").and_then(|path| {
                std::env::split_paths(&path)
                    .map(|dir| dir.join("nft"))
                    .find(|path| path.is_file())
            })
        })
}

fn fake_at(dir: &Path) -> PathBuf {
    let program = dir.join("nft");
    fs::write(&program, FAKE).expect("fake");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).expect("mode");
    program
}

/// `nft -j` answers. `before` is the table listing until a real load, then `after`.
struct Listed {
    root: tempfile::TempDir,
    calls: RefCell<Vec<Vec<String>>>,
    before: Vec<u8>,
    after: Vec<u8>,
    loaded: Cell<bool>,
}

impl Listed {
    fn new(before: Vec<u8>, after: Vec<u8>) -> Self {
        Self {
            root: tempfile::tempdir().expect("root"),
            calls: RefCell::new(Vec::new()),
            before,
            after,
            loaded: Cell::new(false),
        }
    }

    fn loaded_file(&self) -> bool {
        self.calls.borrow().iter().any(|argv| {
            argv.iter().any(|arg| arg == "--file") && argv.iter().all(|arg| arg != "--check")
        })
    }
}

impl crate::System for Listed {
    fn root(&self) -> &Path {
        self.root.path()
    }
    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("run {argv:?}"))
    }
    fn status(&self, _: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("status {argv:?}"))
    }
    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("change {argv:?}"))
    }
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("run_clean {argv:?}"))
    }
    fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
        Err("blob".to_owned())
    }
    fn status_input(
        &self,
        _: u32,
        argv: &[String],
        _: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        let file = argv.iter().any(|arg| arg == "--file");
        let check = argv.iter().any(|arg| arg == "--check");
        if file && !check {
            self.loaded.set(true);
        }
        self.calls.borrow_mut().push(argv.to_vec());
        let stdout = if argv.iter().any(|arg| arg == "tables") {
            tables_json()
        } else if argv.iter().any(|arg| arg == "table") {
            if self.loaded.get() {
                self.after.clone()
            } else {
                self.before.clone()
            }
        } else {
            Vec::new()
        };
        Ok((Some(0), stdout))
    }
}

fn tables_json() -> Vec<u8> {
    json!({
        "nftables": [
            {"metainfo": {"version": "0", "release_name": "test", "json_schema_version": 1}},
            {"table": {"family": "inet", "name": "relay", "handle": 1}}
        ]
    })
    .to_string()
    .into_bytes()
}

fn ruled(flag: Option<&str>) -> Vec<u8> {
    let mut table = json!({"family": "inet", "name": "relay", "handle": 1});
    if let Some(flag) = flag {
        table["flags"] = json!([flag]);
    }
    json!({
        "nftables": [
            {"metainfo": {"version": "0", "release_name": "test", "json_schema_version": 1}},
            {"table": table},
            {"chain": {"family": "inet", "table": "relay", "name": "input", "handle": 2, "type": "filter", "hook": "input", "prio": 0, "policy": "drop"}},
            {"rule": {"family": "inet", "table": "relay", "chain": "input", "handle": 3, "expr": [{"counter": {"packets": 3, "bytes": 4}}, {"drop": null}]}}
        ]
    })
    .to_string()
    .into_bytes()
}

fn mixed_counters() -> Vec<u8> {
    json!({
        "nftables": [
            {"metainfo": {"version": "0", "release_name": "test", "json_schema_version": 1}},
            {"table": {"family": "inet", "name": "relay", "handle": 1}},
            {"counter": {"family": "inet", "table": "relay", "name": "named_one", "packets": 9, "bytes": 9}},
            {"chain": {"family": "inet", "table": "relay", "name": "input", "handle": 2}},
            {"rule": {"family": "inet", "table": "relay", "chain": "input", "handle": 3, "expr": [{"counter": "named_one"}, {"drop": null}]}},
            {"rule": {"family": "inet", "table": "relay", "chain": "input", "handle": 4, "expr": [{"counter": {"packets": 4, "bytes": 8}}, {"drop": null}]}},
            {"chain": {"family": "inet", "table": "relay", "name": "forward", "handle": 5}},
            {"rule": {"family": "inet", "table": "relay", "chain": "forward", "handle": 6, "expr": [{"counter": "named_two"}, {"counter": {"packets": 1, "bytes": 2}}, {"drop": null}]}}
        ]
    })
    .to_string()
    .into_bytes()
}

struct Quiet {
    root: tempfile::TempDir,
    calls: RefCell<Vec<Vec<String>>>,
}

impl Quiet {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("root"),
            calls: RefCell::new(Vec::new()),
        }
    }
}

impl crate::System for Quiet {
    fn root(&self) -> &Path {
        self.root.path()
    }
    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("run {argv:?}"))
    }
    fn status(&self, _: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.calls.borrow_mut().push(argv.to_vec());
        let output = Command::new(&argv[0])
            .args(&argv[1..])
            .output()
            .map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }
    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("change {argv:?}"))
    }
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("run_clean {argv:?}"))
    }
    fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
        Err("blob".to_owned())
    }
    fn status_input(
        &self,
        _: u32,
        argv: &[String],
        _: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        self.calls.borrow_mut().push(argv.to_vec());
        Err(format!("nft {argv:?}"))
    }
}

struct Fake {
    root: tempfile::TempDir,
    program: PathBuf,
    log: PathBuf,
    stdin: PathBuf,
    calls: RefCell<Vec<(Vec<String>, Vec<u8>)>>,
}

impl crate::System for Fake {
    fn root(&self) -> &Path {
        self.root.path()
    }
    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("run {argv:?}"))
    }
    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Quiet {
            root: tempfile::tempdir().expect("root"),
            calls: RefCell::new(Vec::new()),
        }
        .status(seconds, argv)
    }
    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("change {argv:?}"))
    }
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("run_clean {argv:?}"))
    }
    fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
        Err("blob".to_owned())
    }
    fn status_input(
        &self,
        _: u32,
        argv: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        let bytes = stdin.unwrap_or_default().to_vec();
        self.calls.borrow_mut().push((argv.to_vec(), bytes.clone()));
        let mut child = Command::new(&self.program)
            .args(&argv[1..])
            .env("NFT_LOG", &self.log)
            .env("NFT_STDIN", &self.stdin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(&bytes);
        }
        let output = child
            .wait_with_output()
            .map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }
}

struct Net {
    root: tempfile::TempDir,
    child: std::process::Child,
    nft: PathBuf,
    calls: RefCell<Vec<(Vec<String>, Vec<u8>)>>,
    mark: RefCell<usize>,
    stderr: RefCell<String>,
}

impl Net {
    /// A user namespace first, else root through `sudo -n`. A host that can make neither returns none.
    fn open(program: &Path) -> Option<Self> {
        let launchers: &[&[&str]] = &[
            &[
                "unshare",
                "--user",
                "--map-root-user",
                "--net",
                "sleep",
                "infinity",
            ],
            &["sudo", "-n", "unshare", "--net", "sleep", "infinity"],
        ];
        let mut tried = Vec::new();
        for launcher in launchers {
            let child = match Command::new(launcher[0]).args(&launcher[1..]).spawn() {
                Ok(child) => child,
                Err(error) => {
                    tried.push(format!("{launcher:?} did not start: {error}"));
                    continue;
                }
            };
            let mut lab = Self {
                root: tempfile::tempdir().expect("root"),
                child,
                nft: program.to_path_buf(),
                calls: RefCell::new(Vec::new()),
                mark: RefCell::new(0),
                stderr: RefCell::new(String::new()),
            };
            let mut ready = false;
            for _ in 0..50 {
                if lab.raw(&["list", "tables"], None).0 == Some(0) {
                    ready = true;
                    break;
                }
                if lab.child.try_wait().ok().flatten().is_some() {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            if ready {
                return Some(lab);
            }
            tried.push(format!(
                "{launcher:?} left no network namespace: {}",
                lab.stderr.borrow()
            ));
        }
        eprintln!("nftables network proof skipped:\n{}", tried.join("\n"));
        None
    }

    fn install_neighbor(&self) -> Value {
        let script = "table inet neighbor {\n\tchain watch {\n\t\ttype filter hook input priority filter; policy accept;\n\t\tip daddr 192.0.2.9 counter drop\n\t}\n}\n";
        let (code, _, _) = self.raw(&["-f", "-"], Some(script.as_bytes()));
        assert_eq!(code, Some(0), "{}", self.stderr.borrow());
        self.snapshot("neighbor")
    }

    fn snapshot(&self, table: &str) -> Value {
        let (code, stdout, _) = self.raw(&["-j", "list", "table", "inet", table], None);
        assert_eq!(code, Some(0), "{}", self.stderr.borrow());
        serde_json::from_slice(&stdout).expect("json")
    }

    fn handle(&self, table: &str) -> u64 {
        self.snapshot(table)["nftables"]
            .as_array()
            .expect("list")
            .iter()
            .find_map(|object| object.get("table"))
            .expect("table")["handle"]
            .as_u64()
            .expect("handle")
    }

    fn missing(&self, table: &str) -> bool {
        let (code, stdout, _) = self.raw(&["-j", "list", "tables"], None);
        assert_eq!(code, Some(0), "{}", self.stderr.borrow());
        let listed: Value = serde_json::from_slice(&stdout).expect("json");
        !listed["nftables"]
            .as_array()
            .expect("list")
            .iter()
            .any(|object| {
                object.get("table").is_some_and(|table_object| {
                    table_object["name"] == table && table_object["family"] == "inet"
                })
            })
    }

    fn last_script(&self) -> String {
        self.calls
            .borrow()
            .iter()
            .rev()
            .find(|(argv, _)| argv.iter().any(|arg| arg == "--file"))
            .map(|(_, stdin)| String::from_utf8_lossy(stdin).into_owned())
            .unwrap_or_default()
    }

    fn mark(&self) {
        *self.mark.borrow_mut() = self.calls.borrow().len();
    }

    fn since(&self) -> Vec<(Vec<String>, Vec<u8>)> {
        self.calls.borrow()[*self.mark.borrow()..].to_vec()
    }

    fn raw(&self, args: &[&str], stdin: Option<&[u8]>) -> (Option<i32>, Vec<u8>, Vec<u8>) {
        let mut command = Command::new("nsenter");
        command
            .args([
                "--preserve-credentials",
                "-t",
                &self.child.id().to_string(),
                "--user",
                "--net",
            ])
            .arg(&self.nft)
            .args(args);
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("nsenter");
        if let (Some(bytes), Some(mut input)) = (stdin, child.stdin.take()) {
            let _ = input.write_all(bytes);
        }
        let output = child.wait_with_output().expect("nft");
        *self.stderr.borrow_mut() = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.code(), output.stdout, output.stderr)
    }
}

impl Drop for Net {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl crate::System for Net {
    fn root(&self) -> &Path {
        self.root.path()
    }
    fn run(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("run {argv:?}"))
    }
    fn status(&self, _: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        let output = Command::new(&argv[0])
            .args(&argv[1..])
            .output()
            .map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }
    fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("change {argv:?}"))
    }
    fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
        Err(format!("run_clean {argv:?}"))
    }
    fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
        Err("blob".to_owned())
    }
    fn status_input(
        &self,
        _: u32,
        argv: &[String],
        stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        let bytes = stdin.unwrap_or_default().to_vec();
        self.calls.borrow_mut().push((argv.to_vec(), bytes.clone()));
        let rest: Vec<&str> = argv.iter().skip(1).map(String::as_str).collect();
        let (code, stdout, _) = self.raw(&rest, Some(&bytes));
        Ok((code, stdout))
    }
}
