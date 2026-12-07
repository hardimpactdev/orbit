//! The primitives against a fake Incus: a unix socket in a scratch folder that answers scripted replies in order and
//! records each request.

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use super::*;

/// One request the fake saw: method, path, `If-Match` and the body as JSON.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    if_match: Option<String>,
    body: Value,
}

/// One scripted answer: status and JSON body, or a silence that never answers.
enum Reply {
    Json(u16, Value),
    Silent,
    /// A reply written one byte at a time, each after a pause: a server whose every read is short.
    Drip(Duration, Value),
    /// A reply after a delay, as Incus answers a wait only when its timeout ends.
    After(Duration, Box<Reply>),
}

struct Fake {
    _dir: tempfile::TempDir,
    socket: PathBuf,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    fn new(replies: Vec<Reply>) -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        let socket = dir.path().join("unix.socket");
        let listener = UnixListener::bind(&socket).expect("a socket");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        thread::spawn(move || {
            for reply in replies {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut reader = BufReader::new(stream.try_clone().expect("a stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("a request line");
                let mut parts = line.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap_or("").to_owned(),
                    parts.next().unwrap_or("").to_owned(),
                );
                let (mut length, mut if_match) = (0, None);
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).expect("a header");
                    if header == "\r\n" {
                        break;
                    }
                    let (name, value) = header.split_once(':').expect("a header");
                    match name.to_ascii_lowercase().as_str() {
                        "content-length" => length = value.trim().parse().expect("a length"),
                        "if-match" => if_match = Some(value.trim().to_owned()),
                        _ => {}
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).expect("a body");
                let body = if body.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&body).expect("JSON")
                };
                log.lock().expect("the log").push(Seen {
                    method,
                    path,
                    if_match,
                    body,
                });
                let mut stream = stream;
                let reply = match reply {
                    Reply::After(delay, reply) => {
                        thread::sleep(delay);
                        *reply
                    }
                    reply => reply,
                };
                match reply {
                    Reply::Json(status, value) => {
                        let text = value.to_string();
                        let _ = write!(stream, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nETag: \"e1\"\r\nContent-Length: {}\r\n\r\n{text}", text.len());
                    }
                    Reply::Drip(pause, value) => {
                        let text = value.to_string();
                        let answer = format!(
                            "HTTP/1.1 200 X\r\nContent-Length: {}\r\n\r\n{text}",
                            text.len()
                        );
                        for byte in answer.bytes() {
                            thread::sleep(pause);
                            if stream.write_all(&[byte]).is_err() {
                                break;
                            }
                        }
                    }
                    Reply::Silent | Reply::After(..) => thread::sleep(Duration::from_secs(5)),
                }
            }
        });
        Self {
            _dir: dir,
            socket,
            seen,
        }
    }

    fn socket(&self) -> String {
        self.socket.display().to_string()
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("the log").clone()
    }
}

fn ok(metadata: Value) -> Reply {
    let mut envelope = json!({"type": "sync", "status_code": 200});
    envelope["metadata"] = metadata;
    Reply::Json(200, envelope)
}

fn missing() -> Reply {
    Reply::Json(
        404,
        json!({"type": "error", "error_code": 404, "error": "not found"}),
    )
}

fn pool_order(fake: &Fake) -> Value {
    json!({"socket": fake.socket(), "pool": "pool1", "timeout_ms": 2000})
}

#[test]
fn pool_read_answers_the_driver_and_config_of_one_pool() {
    for (driver, config) in [
        (
            "zfs",
            json!({"source": "tank/incus", "zfs.pool_name": "tank/incus", "volume.size": "20GiB"}),
        ),
        (
            "btrfs",
            json!({"source": "/srv/inner-pool/pool", "volatile.initial_source": "/srv/inner-pool/pool"}),
        ),
        ("dir", json!({})),
    ] {
        let fake = Fake::new(vec![ok(
            json!({"name": "pool1", "driver": driver, "config": config, "status": "Created", "used_by": ["/1.0/instances/c1"]}),
        )]);
        let read = pool_read(&pool_order(&fake)).expect("a read");
        assert_eq!(json!(read), json!({"driver": driver, "config": config}));
        assert_eq!(
            fake.seen()
                .iter()
                .map(|seen| (seen.method.as_str(), seen.path.as_str()))
                .collect::<Vec<_>>(),
            [("GET", "/1.0/storage-pools/pool1")]
        );
    }
}

#[test]
fn pool_read_fails_a_missing_pool_and_an_answer_without_the_fields_read() {
    let fake = Fake::new(vec![missing()]);
    assert_eq!(
        pool_read(&pool_order(&fake)).map_err(|failure| failure.code),
        Err("incus.pool_missing")
    );
    for answer in [
        json!({"name": "pool2", "driver": "zfs", "config": {}}),
        json!({"name": "pool1", "config": {}}),
        json!({"name": "pool1", "driver": 1, "config": {}}),
        json!({"name": "pool1", "driver": "zfs"}),
        json!({"name": "pool1", "driver": "zfs", "config": {"size": 7}}),
    ] {
        let fake = Fake::new(vec![ok(answer.clone())]);
        assert_eq!(
            pool_read(&pool_order(&fake)).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{answer}"
        );
    }
    let fake = Fake::new(vec![Reply::Json(
        500,
        json!({"type": "error", "error_code": 500, "error": "boom"}),
    )]);
    assert_eq!(
        pool_read(&pool_order(&fake)).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
}

#[test]
fn pool_read_refuses_its_input_before_any_request() {
    let fake = Fake::new(vec![]);
    for (field, value) in [
        ("pool", json!("a/b")),
        ("pool", json!("")),
        ("timeout_ms", json!(999)),
        ("timeout_ms", json!(600_001)),
        ("socket", json!("relative")),
        ("project", json!("p1")),
        ("command", json!("ls")),
    ] {
        let mut input = pool_order(&fake);
        input[field] = value.clone();
        assert_eq!(
            pool_read(&input).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{field} {value}"
        );
    }
    assert!(fake.seen().is_empty());
}

#[test]
fn pool_read_takes_any_pool_name_incus_admits_and_encodes_it() {
    let long = "p".repeat(64);
    for (pool, path) in [
        ("pool#1:a", "pool%231%3Aa".to_owned()),
        (long.as_str(), long.clone()),
        ("a%41", "a%2541".to_owned()),
    ] {
        let fake = Fake::new(vec![ok(
            json!({"name": pool, "driver": "zfs", "config": {}}),
        )]);
        let mut input = pool_order(&fake);
        input["pool"] = json!(pool);
        assert_eq!(
            json!(pool_read(&input).expect("a read")),
            json!({"driver": "zfs", "config": {}}),
            "{pool}"
        );
        assert_eq!(
            fake.seen()[0].path,
            format!("/1.0/storage-pools/{path}"),
            "{pool}"
        );
    }
}

#[test]
fn a_missing_socket_is_unreachable() {
    let input = json!({"socket": "/nonexistent/unix.socket", "pool": "pool1", "timeout_ms": 2000});
    assert_eq!(
        pool_read(&input).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
}

#[test]
fn a_silent_incus_times_out_within_the_input_bound() {
    let fake = Fake::new(vec![Reply::Silent]);
    let mut input = pool_order(&fake);
    input["timeout_ms"] = json!(1000);
    let started = std::time::Instant::now();
    assert_eq!(
        pool_read(&input).map_err(|failure| failure.code),
        Err("incus.operation_timeout")
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "bounded by timeout_ms"
    );
}

#[test]
fn an_answer_in_fragments_cannot_stretch_the_deadline() {
    let fake = Fake::new(vec![Reply::Drip(
        Duration::from_millis(50),
        json!({"type": "sync", "metadata": {"name": "pool1", "driver": "zfs", "config": {}}}),
    )]);
    let mut input = pool_order(&fake);
    input["timeout_ms"] = json!(1000);
    let started = std::time::Instant::now();
    assert_eq!(
        pool_read(&input).map_err(|failure| failure.code),
        Err("incus.operation_timeout")
    );
    assert!(
        started.elapsed() < Duration::from_millis(1500),
        "one wall-clock deadline: {:?}",
        started.elapsed()
    );
}

fn queued() -> Reply {
    Reply::Json(
        202,
        json!({"type": "async", "status_code": 100, "operation": "/1.0/operations/op1"}),
    )
}

fn finished(code: u64) -> Reply {
    ok(
        json!({"status_code": code, "status": if code == 200 { "Success" } else { "Failure" }, "err": if code == 200 { "" } else { "copy failed" }}),
    )
}

fn instance(devices: Value) -> Value {
    let mut instance = json!({"name": "c1", "status": "Stopped", "architecture": "x86_64", "config": {"limits.cpu": "1"},
        "ephemeral": false, "profiles": ["default"], "stateful": false, "description": "", "expanded_devices": {"root": {}}});
    instance["devices"] = devices;
    instance
}

fn device(fake: &Fake, state: &str) -> Value {
    let mut input = json!({"socket": fake.socket(), "project": "p1", "instance": "c1", "device": "data", "state": state, "timeout_ms": 2000});
    if state == "present" {
        input["config"] = json!({"type": "disk", "pool": "pool1", "source": "v1", "path": "/data"});
    }
    input
}

fn codes(result: Result<u32, Failure>) -> Result<u32, &'static str> {
    result.map_err(|failure| failure.code)
}

#[test]
fn device_present_writes_only_its_key_and_waits_for_the_operation() {
    let other = json!({"eth0": {"type": "nic", "network": "br0"}});
    let mut both = other.clone();
    both["data"] = data();
    let fake = Fake::new(vec![
        ok(instance(other)),
        queued(),
        finished(200),
        ok(instance(both.clone())),
    ]);
    assert_eq!(device_ensure(&device(&fake, "present")), Ok(1));
    let seen = fake.seen();
    assert_eq!(
        (
            seen[1].method.as_str(),
            seen[1].path.as_str(),
            seen[1].if_match.as_deref()
        ),
        ("PUT", "/1.0/instances/c1?project=p1", Some("\"e1\""))
    );
    assert_eq!(seen[1].body["devices"], both);
    assert_eq!(seen[1].body["config"], json!({"limits.cpu": "1"}));
    assert!(seen[1].body.get("expanded_devices").is_none() && seen[1].body.get("status").is_none());
    assert_eq!(seen[2].path, "/1.0/operations/op1/wait?timeout=1");
}

#[test]
fn device_repeat_answers_zero_and_absent_removes_only_its_key() {
    let fake = Fake::new(vec![ok(instance(json!({"data": data()})))]);
    assert_eq!(device_ensure(&device(&fake, "present")), Ok(0));

    let fake = Fake::new(vec![
        ok(instance(json!({"data": data(), "eth0": {"type": "nic"}}))),
        ok(json!({})),
        ok(instance(json!({"eth0": {"type": "nic"}}))),
    ]);
    assert_eq!(device_ensure(&device(&fake, "absent")), Ok(1));
    assert_eq!(
        fake.seen()[1].body["devices"],
        json!({"eth0": {"type": "nic"}})
    );

    let fake = Fake::new(vec![ok(instance(json!({"eth0": {"type": "nic"}})))]);
    assert_eq!(device_ensure(&device(&fake, "absent")), Ok(0));
}

#[test]
fn device_refusals() {
    let fake = Fake::new(vec![missing()]);
    assert_eq!(
        device_ensure(&device(&fake, "present")).map_err(|failure| failure.code),
        Err("incus.instance_missing")
    );

    let fake = Fake::new(vec![]);
    let mut untyped = device(&fake, "present");
    untyped["config"] = json!({"path": "/data"});
    let mut absent_with_config = device(&fake, "present");
    absent_with_config["state"] = json!("absent");
    for input in [untyped, absent_with_config] {
        assert_eq!(
            device_ensure(&input).map_err(|failure| failure.code),
            Err("incus.input_invalid")
        );
    }
    assert!(fake.seen().is_empty());
}

#[test]
fn device_refuses_a_dependent_disk_and_padded_values() {
    let fake = Fake::new(vec![]);
    for config in [
        json!({"type": "disk", "pool": "pool1", "source": "v1", "path": "/data", "dependent": "true"}),
        json!({"type": "disk", "path": "/data "}),
        json!({"type": "disk", "path": ""}),
    ] {
        let mut input = device(&fake, "present");
        input["config"] = config;
        assert_eq!(codes(device_ensure(&input)), Err("incus.input_invalid"));
    }
    assert!(fake.seen().is_empty());

    // An existing dependent disk is never changed or removed: Incus would remove its volume with it.
    let mut dependent = data();
    dependent["dependent"] = json!("yes");
    for state in ["present", "absent"] {
        let fake = Fake::new(vec![ok(instance(json!({"data": dependent.clone()})))]);
        assert_eq!(
            codes(device_ensure(&device(&fake, state))),
            Err("incus.device_dependent")
        );
        assert_eq!(fake.seen().len(), 1);
    }
}

#[test]
fn a_failed_operation_fails_and_a_running_one_times_out() {
    let fake = Fake::new(vec![ok(instance(json!({}))), queued(), finished(400)]);
    assert_eq!(
        device_ensure(&device(&fake, "present")).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );

    let running = || Reply::After(Duration::from_millis(400), Box::new(finished(103)));
    let fake = Fake::new(vec![
        ok(instance(json!({}))),
        queued(),
        running(),
        running(),
        running(),
        running(),
    ]);
    let mut input = device(&fake, "present");
    input["timeout_ms"] = json!(1000);
    assert_eq!(
        device_ensure(&input).map_err(|failure| failure.code),
        Err("incus.operation_timeout")
    );
}

fn data() -> Value {
    json!({"type": "disk", "pool": "pool1", "source": "v1", "path": "/data"})
}

// ---- incus.acl.ensure (ported from the old agent's crates/incus/src/resource_tests.rs) ----

fn rule() -> Value {
    json!({"action": "allow", "state": "enabled", "destination": "10.0.0.1", "protocol": "tcp", "destination_port": "443"})
}

/// The rule as Incus answers it: every field, empty when unset.
fn stored_rule() -> Value {
    json!({"action": "allow", "state": "enabled", "description": "", "source": "", "destination": "10.0.0.1", "protocol": "tcp",
        "source_port": "", "destination_port": "443", "icmp_type": "", "icmp_code": ""})
}

fn acl(fake: &Fake, state: &str) -> Value {
    let mut input = json!({"socket": fake.socket(), "project": "p1", "name": "a1", "state": state, "timeout_ms": 2000});
    if state == "present" {
        input["egress"] = json!([rule()]);
    }
    input
}

fn stored_acl(used_by: Value) -> Value {
    let mut acl = json!({"name": "a1", "description": "", "config": {}, "ingress": [], "egress": [stored_rule()]});
    acl["used_by"] = used_by;
    acl
}

#[test]
fn acl_present_creates_and_reads_back() {
    let fake = Fake::new(vec![missing(), ok(json!({})), ok(stored_acl(json!([])))]);
    assert_eq!(acl_ensure(&acl(&fake, "present")), Ok(1));
    let seen = fake.seen();
    assert_eq!(
        (seen[0].method.as_str(), seen[0].path.as_str()),
        ("GET", "/1.0/network-acls/a1?project=p1")
    );
    assert_eq!(
        (seen[1].method.as_str(), seen[1].path.as_str()),
        ("POST", "/1.0/network-acls?project=p1")
    );
    assert_eq!(seen[1].body["name"], "a1");
    assert_eq!(seen[1].body["egress"][0]["destination_port"], "443");
    assert_eq!(seen[2].method, "GET");
}

#[test]
fn acl_repeat_answers_zero() {
    let fake = Fake::new(vec![Reply::Json(
        200,
        json!({"type": "sync", "metadata": stored_acl(json!([]))}),
    )]);
    assert_eq!(acl_ensure(&acl(&fake, "present")), Ok(0));
    assert_eq!(fake.seen().len(), 1);
}

#[test]
fn acl_that_differs_is_replaced_under_its_etag() {
    let mut old = stored_acl(json!([]));
    old["egress"] = json!([]);
    let fake = Fake::new(vec![ok(old), ok(json!({})), ok(stored_acl(json!([])))]);
    assert_eq!(acl_ensure(&acl(&fake, "present")), Ok(1));
    let seen = fake.seen();
    assert_eq!(
        (seen[1].method.as_str(), seen[1].if_match.as_deref()),
        ("PUT", Some("\"e1\""))
    );
}

#[test]
fn acl_absent_deletes_only_an_unused_acl() {
    let fake = Fake::new(vec![ok(stored_acl(json!([]))), ok(json!({})), missing()]);
    assert_eq!(acl_ensure(&acl(&fake, "absent")), Ok(1));
    assert_eq!(
        (fake.seen()[1].method.as_str(), fake.seen()[1].path.as_str()),
        ("DELETE", "/1.0/network-acls/a1?project=p1")
    );
    // A DELETE carries no body: Incus answers without reading one, and an unread body resets the connection.
    assert_eq!(fake.seen()[1].body, Value::Null);

    let fake = Fake::new(vec![missing()]);
    assert_eq!(acl_ensure(&acl(&fake, "absent")), Ok(0));

    let fake = Fake::new(vec![ok(stored_acl(json!(["/1.0/instances/c1"])))]);
    assert_eq!(
        acl_ensure(&acl(&fake, "absent")).map_err(|failure| failure.code),
        Err("incus.acl_in_use")
    );
    assert_eq!(fake.seen().len(), 1);
}

#[test]
fn acl_refuses_unknown_fields_bad_names_and_rules_before_any_request() {
    let fake = Fake::new(vec![]);
    for input in [
        json!({"socket": fake.socket(), "project": "p1", "name": "a1", "state": "present", "timeout_ms": 2000, "command": "rm"}),
        json!({"socket": fake.socket(), "project": "p1", "name": "../a1", "state": "present", "timeout_ms": 2000}),
        json!({"socket": fake.socket(), "project": "p1", "name": "a1", "state": "present", "timeout_ms": 0}),
        json!({"socket": "relative.socket", "project": "p1", "name": "a1", "state": "present", "timeout_ms": 2000}),
        json!({"socket": fake.socket(), "project": "p1", "name": "a1", "state": "present", "timeout_ms": 2000, "egress": [{"action": "run", "state": "enabled"}]}),
        json!({"socket": fake.socket(), "project": "p1", "name": "a1", "state": "present", "timeout_ms": 2000, "egress": [{"action": "allow", "state": "enabled", "argv": "x"}]}),
        json!({"socket": fake.socket(), "project": "p1", "name": "a1", "state": "absent", "timeout_ms": 2000, "egress": [rule()]}),
        json!({"socket": fake.socket(), "project": "p1", "name": "a1", "state": "absent", "timeout_ms": 2000, "etag": "\"t1\""}),
    ] {
        assert_eq!(
            acl_ensure(&input).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{input}"
        );
    }
    assert!(fake.seen().is_empty());
}
