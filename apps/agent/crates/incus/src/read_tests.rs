//! `incus.instance.read` against a fake Incus that answers one canned envelope on a unix socket in a scratch folder.

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{instance_read, InstanceRead, Snapshot};

struct Fake {
    _dir: tempfile::TempDir,
    socket: String,
    /// Every request line the fake received.
    requests: Arc<Mutex<Vec<String>>>,
}

impl Fake {
    /// A fake that answers every request with `code` and `envelope`.
    fn answering(code: u16, envelope: Value) -> Self {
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
                seen.lock()
                    .expect("requests")
                    .push(head.lines().next().expect("a request line").to_owned());
                let text = envelope.to_string();
                let reply = format!("HTTP/1.0 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{text}", text.len());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        Self {
            _dir: dir,
            socket: socket.display().to_string(),
            requests,
        }
    }

    fn instance(metadata: &Value) -> Self {
        Self::answering(
            200,
            json!({"type": "sync", "status": "Success", "status_code": 200, "metadata": metadata}),
        )
    }

    fn order(&self) -> Value {
        json!({"socket": self.socket, "project": "throwaway", "name": "copy-1", "timeout_seconds": 5})
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests").clone()
    }
}

#[test]
fn answers_the_status_config_and_snapshots_of_one_instance_in_one_get() {
    let fake = Fake::instance(&json!({
        "name": "copy-1",
        "status": "Stopped",
        "config": {"image.os": "Debian", "user.source_snapshot": "seeds/seed/base", "volatile.uuid": "0b8f", "volatile.base_image": "abc"},
        "expanded_config": {"limits.cpu": "2"},
        "snapshots": [
            {"name": "base", "created_at": "2026-11-28T10:00:00Z", "stateful": false},
            {"name": "after", "created_at": "2026-11-28T11:00:00Z", "stateful": false},
        ],
        "state": {"status": "Stopped"},
    }));
    let read = instance_read(&fake.order()).expect("a read");
    let InstanceRead::Present {
        status,
        config,
        snapshots,
    } = read
    else {
        panic!("present: {read:?}")
    };
    assert_eq!(status, "Stopped");
    assert_eq!(
        config.get("volatile.uuid").map(String::as_str),
        Some("0b8f")
    );
    assert_eq!(
        config.get("user.source_snapshot").map(String::as_str),
        Some("seeds/seed/base")
    );
    assert!(
        !config.contains_key("limits.cpu"),
        "a profile's key is not the instance's own config"
    );
    assert_eq!(
        snapshots,
        vec![
            Snapshot {
                name: "base".to_owned(),
                created_at: "2026-11-28T10:00:00Z".to_owned()
            },
            Snapshot {
                name: "after".to_owned(),
                created_at: "2026-11-28T11:00:00Z".to_owned()
            },
        ]
    );
    assert_eq!(
        fake.requests(),
        ["GET /1.0/instances/copy-1?project=throwaway&recursion=1 HTTP/1.0"],
        "one read, no change"
    );
}

#[test]
fn serializes_as_the_receipt_output() {
    let fake = Fake::instance(
        &json!({"name": "copy-1", "status": "Running", "config": {"volatile.uuid": "u"}, "snapshots": null}),
    );
    let read = instance_read(&fake.order()).expect("a read");
    assert_eq!(
        serde_json::to_value(&read).expect("JSON"),
        json!({"state": "present", "status": "Running", "config": {"volatile.uuid": "u"}, "snapshots": []})
    );
    assert_eq!(
        serde_json::to_value(&InstanceRead::Absent).expect("JSON"),
        json!({"state": "absent"})
    );
}

#[test]
fn a_missing_instance_reads_absent() {
    let fake = Fake::answering(
        404,
        json!({"type": "error", "error": "Instance not found", "error_code": 404}),
    );
    assert_eq!(instance_read(&fake.order()), Ok(InstanceRead::Absent));
}

#[test]
fn every_other_incus_error_fails() {
    for code in [403_u16, 500] {
        let fake = Fake::answering(
            code,
            json!({"type": "error", "error": "no", "error_code": code}),
        );
        assert_eq!(
            instance_read(&fake.order()).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "HTTP {code}"
        );
    }
}

#[test]
fn an_answer_without_the_fields_read_fails() {
    for metadata in [
        json!({"name": "copy-1", "status": "Stopped", "config": {}}),
        json!({"name": "copy-1", "config": {}, "snapshots": null}),
        json!({"name": "copy-1", "status": "Stopped", "snapshots": null}),
        json!({"name": "copy-1", "status": "Stopped", "config": {"limits.cpu": 2}, "snapshots": null}),
        json!({"name": "copy-1", "status": "Stopped", "config": {}, "snapshots": [{"name": "base"}]}),
        json!({"name": "other", "status": "Stopped", "config": {}, "snapshots": null}),
    ] {
        let fake = Fake::instance(&metadata);
        assert_eq!(
            instance_read(&fake.order()).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{metadata}"
        );
    }
}

#[test]
fn an_unreachable_socket_fails() {
    let order = json!({"socket": "/nonexistent/incus.socket", "project": "throwaway", "name": "copy-1", "timeout_seconds": 1});
    assert_eq!(
        instance_read(&order).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
}

#[test]
fn refuses_an_input_outside_its_shape_before_any_request() {
    let fake = Fake::instance(&json!({}));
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
        assert_eq!(
            instance_read(&order).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{order}"
        );
    }
    assert!(
        fake.requests().is_empty(),
        "no request before the input is valid"
    );
}
