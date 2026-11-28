//! `incus.instance.read` against a fake Incus that answers its REST API on a unix socket in a scratch folder.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{instance_read, InstanceRead, Snapshot};

const INSTANCE: &str = "/1.0/instances/copy-1?project=throwaway";
const SNAPSHOTS: &str = "/1.0/instances/copy-1/snapshots?project=throwaway";

struct Fake {
    _dir: tempfile::TempDir,
    socket: String,
    /// Every request target the fake received, with its size of answer.
    requests: Arc<Mutex<Vec<(String, usize)>>>,
}

fn sync(metadata: &Value) -> (u16, Value) {
    (200, json!({"type": "sync", "status": "Success", "status_code": 200, "metadata": metadata}))
}

fn error(code: u16) -> (u16, Value) {
    (code, json!({"type": "error", "error": "no", "error_code": code}))
}

/// A snapshot name as one percent-encoded path part, every byte but the unreserved ones escaped.
fn encoded(name: &str) -> String {
    name.bytes()
        .map(|byte| if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) { char::from(byte).to_string() } else { format!("%{byte:02X}") })
        .collect()
}

impl Fake {
    /// A fake that answers each request target from `routes`, and 404 for any other.
    fn new(routes: BTreeMap<String, (u16, Value)>) -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("unix.socket");
        let listener = UnixListener::bind(&socket).expect("the fake socket");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut raw = Vec::new();
                let mut buffer = [0_u8; 4096];
                while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).expect("a request");
                    raw.extend_from_slice(&buffer[..read]);
                }
                let head = String::from_utf8(raw).expect("UTF-8 headers");
                let line = head.lines().next().expect("a request line").to_owned();
                assert!(line.starts_with("GET ") && line.ends_with(" HTTP/1.0"), "a read only: {line}");
                let target = line.split(' ').nth(1).expect("a target").to_owned();
                let (code, envelope) = routes.get(&target).cloned().unwrap_or_else(|| error(404));
                let text = envelope.to_string();
                seen.lock().expect("requests").push((target, text.len()));
                let reply = format!("HTTP/1.0 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}", text.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        Self { _dir: dir, socket: socket.display().to_string(), requests }
    }

    /// A fake that holds `copy-1` with `metadata` and the snapshots `(name, created_at, config)`.
    fn instance(metadata: &Value, snapshots: &[(&str, &str, Value)]) -> Self {
        let mut routes = BTreeMap::new();
        routes.insert(INSTANCE.to_owned(), sync(metadata));
        // Incus lists each snapshot with its project and its name not escaped; the read asks for it encoded twice, since Incus
        // unescapes it twice.
        let urls: Vec<String> = snapshots.iter().map(|(name, ..)| format!("/1.0/instances/copy-1/snapshots/{name}?project=throwaway")).collect();
        routes.insert(SNAPSHOTS.to_owned(), sync(&json!(urls)));
        for (name, created_at, config) in snapshots {
            routes.insert(
                format!("/1.0/instances/copy-1/snapshots/{}?project=throwaway", encoded(&encoded(name))),
                sync(&json!({"name": name, "created_at": created_at, "config": config, "expanded_config": config, "stateful": false})),
            );
        }
        Self::new(routes)
    }

    fn order(&self) -> Value {
        json!({"socket": self.socket, "project": "throwaway", "name": "copy-1", "timeout_seconds": 5})
    }

    fn targets(&self) -> Vec<String> {
        self.requests.lock().expect("requests").iter().map(|(target, _)| target.clone()).collect()
    }

    fn largest_answer(&self) -> usize {
        self.requests.lock().expect("requests").iter().map(|(_, size)| *size).max().unwrap_or(0)
    }
}

#[test]
fn answers_the_status_config_and_snapshots_of_one_instance_without_recursion() {
    let fake = Fake::instance(
        &json!({
            "name": "copy-1",
            "status": "Stopped",
            "config": {"image.os": "Debian", "user.source_snapshot": "seeds/seed/base", "volatile.uuid": "0b8f"},
            "expanded_config": {"limits.cpu": "2"},
        }),
        &[("base", "2026-11-28T10:00:00Z", json!({})), ("after", "2026-11-28T11:00:00Z", json!({}))],
    );
    let read = instance_read(&fake.order()).expect("a read");
    let InstanceRead::Present { status, config, snapshots } = read else { panic!("present: {read:?}") };
    assert_eq!(status, "Stopped");
    assert_eq!(config.get("volatile.uuid").map(String::as_str), Some("0b8f"));
    assert_eq!(config.get("user.source_snapshot").map(String::as_str), Some("seeds/seed/base"));
    assert!(!config.contains_key("limits.cpu"), "a profile's key is not the instance's own config");
    assert_eq!(
        snapshots,
        vec![
            Snapshot { name: "base".to_owned(), created_at: "2026-11-28T10:00:00Z".to_owned() },
            Snapshot { name: "after".to_owned(), created_at: "2026-11-28T11:00:00Z".to_owned() },
        ]
    );
    assert_eq!(
        fake.targets(),
        [
            INSTANCE,
            SNAPSHOTS,
            "/1.0/instances/copy-1/snapshots/base?project=throwaway",
            "/1.0/instances/copy-1/snapshots/after?project=throwaway"
        ],
        "reads only, and never a recursive one"
    );
}

#[test]
fn a_long_snapshot_history_with_large_configs_reads_one_snapshot_at_a_time() {
    // 18 snapshots of 300 KB of configuration each, twice with the expanded one: 10.8 MB together, more than the 4 MB one
    // answer may carry.
    let history = json!({"user.user-data": "x".repeat(300 * 1024)});
    let names: Vec<String> = (0..18).map(|index| format!("snap-{index}")).collect();
    let snapshots: Vec<(&str, &str, Value)> =
        names.iter().map(|name| (name.as_str(), "2026-11-28T10:00:00Z", history.clone())).collect();
    let fake = Fake::instance(&json!({"name": "copy-1", "status": "Running", "config": {"volatile.uuid": "u"}}), &snapshots);
    let read = instance_read(&fake.order()).expect("a read");
    let InstanceRead::Present { snapshots, .. } = read else { panic!("present: {read:?}") };
    assert_eq!(snapshots.iter().map(|snapshot| snapshot.name.as_str()).collect::<Vec<_>>(), names);
    assert!(fake.largest_answer() < 1024 * 1024, "one answer holds one snapshot: {} bytes", fake.largest_answer());
    assert!(fake.targets().iter().all(|target| !target.contains("recursion")));
}

#[test]
fn reads_any_snapshot_name_incus_admits() {
    let long = "a1".repeat(32);
    let fake = Fake::instance(
        &json!({"name": "copy-1", "status": "Stopped", "config": {}}),
        &[("2026-11-28T13:00:00Z", "2026-11-28T13:00:00Z", json!({})), (long.as_str(), "2026-11-28T13:01:00Z", json!({}))],
    );
    let read = instance_read(&fake.order()).expect("a read");
    let InstanceRead::Present { snapshots, .. } = read else { panic!("present: {read:?}") };
    assert_eq!(snapshots.iter().map(|snapshot| snapshot.name.as_str()).collect::<Vec<_>>(), ["2026-11-28T13:00:00Z", long.as_str()]);
    assert!(
        fake.targets().contains(&"/1.0/instances/copy-1/snapshots/2026-11-28T13%253A00%253A00Z?project=throwaway".to_owned()),
        "the name goes back percent-encoded: {:?}",
        fake.targets()
    );
}

#[test]
fn takes_each_listed_name_as_it_stands_and_reads_it_by_that_name() {
    // Incus lists names unescaped: `seed%41` is not `seedA`, `build%1` is no broken escape, and DEL is a name's own byte.
    let fake = Fake::instance(
        &json!({"name": "copy-1", "status": "Stopped", "config": {}}),
        &[
            ("seedA", "2026-11-28T10:00:00Z", json!({})),
            ("seed%41", "2026-11-28T11:00:00Z", json!({})),
            ("build%1", "2026-11-28T12:00:00Z", json!({})),
            ("a\u{7f}b", "2026-11-28T13:00:00Z", json!({})),
        ],
    );
    let read = instance_read(&fake.order()).expect("a read");
    let InstanceRead::Present { snapshots, .. } = read else { panic!("present: {read:?}") };
    assert_eq!(
        snapshots,
        [("seedA", "2026-11-28T10:00:00Z"), ("seed%41", "2026-11-28T11:00:00Z"), ("build%1", "2026-11-28T12:00:00Z"), ("a\u{7f}b", "2026-11-28T13:00:00Z")]
            .map(|(name, created_at)| Snapshot { name: name.to_owned(), created_at: created_at.to_owned() })
    );
    for target in [
        "/1.0/instances/copy-1/snapshots/seedA?project=throwaway",
        "/1.0/instances/copy-1/snapshots/seed%252541?project=throwaway",
        "/1.0/instances/copy-1/snapshots/build%25251?project=throwaway",
        "/1.0/instances/copy-1/snapshots/a%257Fb?project=throwaway",
    ] {
        assert!(fake.targets().contains(&target.to_owned()), "{target} in {:?}", fake.targets());
    }
}

#[test]
fn refuses_a_snapshot_answer_for_another_name() {
    let fake = Fake::new(BTreeMap::from([
        (INSTANCE.to_owned(), sync(&json!({"name": "copy-1", "status": "Stopped", "config": {}}))),
        (SNAPSHOTS.to_owned(), sync(&json!(["/1.0/instances/copy-1/snapshots/seed%41?project=throwaway"]))),
        ("/1.0/instances/copy-1/snapshots/seed%252541?project=throwaway".to_owned(), sync(&json!({"name": "seedA", "created_at": "2026-11-28T10:00:00Z"}))),
    ]));
    assert_eq!(instance_read(&fake.order()).map_err(|failure| failure.code), Err("incus.api_failed"));
}

#[test]
fn refuses_a_snapshot_url_of_another_instance_or_project() {
    let present = sync(&json!({"name": "copy-1", "status": "Stopped", "config": {}}));
    for url in [
        "/1.0/instances/other/snapshots/base?project=throwaway",
        "/1.0/instances/copy-1/snapshots/base?project=other",
        "/1.0/instances/copy-1/snapshots/base",
        "/1.0/instances/copy-1/snapshots/base?project=throwaway&project=other",
        "/1.0/instances/copy-10/snapshots/base?project=throwaway",
        "/1.0/instances/copy-1/snapshots/?project=throwaway",
        "/1.0/instances/copy-1/snapshots/a/b?project=throwaway",
        "/1.0/instances/copy-1/snapshots/..?project=throwaway",
    ] {
        let fake = Fake::new(BTreeMap::from([(INSTANCE.to_owned(), present.clone()), (SNAPSHOTS.to_owned(), sync(&json!([url])))]));
        assert_eq!(instance_read(&fake.order()).map_err(|failure| failure.code), Err("incus.api_failed"), "{url}");
        assert_eq!(fake.targets(), [INSTANCE, SNAPSHOTS], "no read of {url}");
    }
}

#[test]
fn serializes_as_the_receipt_output() {
    let fake = Fake::new(BTreeMap::from([
        (INSTANCE.to_owned(), sync(&json!({"name": "copy-1", "status": "Running", "config": {"volatile.uuid": "u"}}))),
        (SNAPSHOTS.to_owned(), sync(&json!([]))),
    ]));
    let read = instance_read(&fake.order()).expect("a read");
    assert_eq!(serde_json::to_value(&read).expect("JSON"), json!({"state": "present", "status": "Running", "config": {"volatile.uuid": "u"}, "snapshots": []}));
    assert_eq!(serde_json::to_value(&InstanceRead::Absent).expect("JSON"), json!({"state": "absent"}));
}

#[test]
fn a_missing_instance_reads_absent() {
    let fake = Fake::new(BTreeMap::new());
    assert_eq!(instance_read(&fake.order()), Ok(InstanceRead::Absent));
    assert_eq!(fake.targets(), [INSTANCE]);
}

#[test]
fn every_other_incus_error_fails() {
    let present = sync(&json!({"name": "copy-1", "status": "Stopped", "config": {}}));
    let base = "/1.0/instances/copy-1/snapshots/base?project=throwaway".to_owned();
    for routes in [
        BTreeMap::from([(INSTANCE.to_owned(), error(403))]),
        BTreeMap::from([(INSTANCE.to_owned(), error(500))]),
        // The snapshot list or one snapshot fails, a gone one included.
        BTreeMap::from([(INSTANCE.to_owned(), present.clone()), (SNAPSHOTS.to_owned(), error(500))]),
        BTreeMap::from([(INSTANCE.to_owned(), present.clone()), (SNAPSHOTS.to_owned(), error(404))]),
        BTreeMap::from([
            (INSTANCE.to_owned(), present),
            (SNAPSHOTS.to_owned(), sync(&json!(["/1.0/instances/copy-1/snapshots/base?project=throwaway"]))),
            (base, error(404)),
        ]),
    ] {
        let fake = Fake::new(routes.clone());
        assert_eq!(instance_read(&fake.order()).map_err(|failure| failure.code), Err("incus.api_failed"), "{routes:?}");
    }
}

#[test]
fn an_answer_without_the_fields_read_fails() {
    let present = sync(&json!({"name": "copy-1", "status": "Stopped", "config": {}}));
    let mut cases: Vec<BTreeMap<String, (u16, Value)>> = [
        json!({"name": "copy-1", "config": {}}),
        json!({"name": "copy-1", "status": "Stopped"}),
        json!({"name": "copy-1", "status": "Stopped", "config": {"limits.cpu": 2}}),
        json!({"name": "other", "status": "Stopped", "config": {}}),
    ]
    .iter()
    .map(|metadata| BTreeMap::from([(INSTANCE.to_owned(), sync(metadata)), (SNAPSHOTS.to_owned(), sync(&json!([])))]))
    .collect();
    for urls in [json!(["/1.0/instances/copy-1/snapshots/a/b?project=throwaway"]), json!({})] {
        cases.push(BTreeMap::from([(INSTANCE.to_owned(), present.clone()), (SNAPSHOTS.to_owned(), sync(&urls))]));
    }
    cases.push(BTreeMap::from([
        (INSTANCE.to_owned(), present),
        (SNAPSHOTS.to_owned(), sync(&json!(["/1.0/instances/copy-1/snapshots/base?project=throwaway"]))),
        ("/1.0/instances/copy-1/snapshots/base?project=throwaway".to_owned(), sync(&json!({"name": "base"}))),
    ]));
    for routes in cases {
        let fake = Fake::new(routes.clone());
        assert_eq!(instance_read(&fake.order()).map_err(|failure| failure.code), Err("incus.api_failed"), "{routes:?}");
    }
}

#[test]
fn an_unreachable_socket_fails() {
    let order = json!({"socket": "/nonexistent/incus.socket", "project": "throwaway", "name": "copy-1", "timeout_seconds": 1});
    assert_eq!(instance_read(&order).map_err(|failure| failure.code), Err("incus.api_failed"));
}

#[test]
fn refuses_an_input_outside_its_shape_before_any_request() {
    let fake = Fake::new(BTreeMap::new());
    let base = fake.order();
    let mut cases = Vec::new();
    for (key, value) in [
        ("project", json!("a/b")),
        ("project", json!("*")),
        ("name", json!("copy-1/snapshots")),
        ("name", json!("1copy")),
        ("name", json!("copy?project=other")),
        ("socket", json!("relative.socket")),
        ("socket", json!("/var/../tmp/s")),
        ("timeout_seconds", json!(0)),
        ("timeout_seconds", json!(601)),
        ("command", json!(["incus", "list"])),
    ] {
        let mut order = base.clone();
        order[key] = value;
        cases.push(order);
    }
    let mut missing = base;
    missing.as_object_mut().expect("an object").remove("name");
    cases.push(missing);
    for order in cases {
        assert_eq!(instance_read(&order).map_err(|failure| failure.code), Err("incus.input_invalid"), "{order}");
    }
    assert!(fake.targets().is_empty(), "no request before the input is valid");
}
