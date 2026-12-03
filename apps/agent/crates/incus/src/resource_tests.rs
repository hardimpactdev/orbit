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

/// One request the fake saw: method, path, `If-Match`, the body's length and the body as JSON.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    if_match: Option<String>,
    length: usize,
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
    /// A connection closed without an answer, as a dropped request.
    Drop,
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
                    length,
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
                        let answer = format!("HTTP/1.1 200 X\r\nContent-Length: {}\r\n\r\n{text}", text.len());
                        for byte in answer.bytes() {
                            thread::sleep(pause);
                            if stream.write_all(&[byte]).is_err() {
                                break;
                            }
                        }
                    }
                    Reply::Silent | Reply::After(..) => thread::sleep(Duration::from_secs(5)),
                    Reply::Drop => {}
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
    assert_eq!(fake.seen()[1].length, 0);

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

#[test]
fn an_api_error_and_a_wrong_read_back_fail() {
    let fake = Fake::new(vec![
        missing(),
        Reply::Json(
            400,
            json!({"type": "error", "error_code": 400, "error": "bad rule"}),
        ),
    ]);
    assert_eq!(
        acl_ensure(&acl(&fake, "present")).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );

    let fake = Fake::new(vec![missing(), ok(json!({})), ok(json!({"egress": []}))]);
    assert_eq!(
        acl_ensure(&acl(&fake, "present")).map_err(|failure| failure.code),
        Err("incus.not_converged")
    );

    let fake = Fake::new(vec![Reply::Json(
        500,
        json!({"type": "error", "error": "database"}),
    )]);
    assert_eq!(
        acl_ensure(&acl(&fake, "present")).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
}

#[test]
fn a_missing_socket_is_unreachable() {
    let input = json!({"socket": "/nonexistent/unix.socket", "project": "p1", "name": "a1", "state": "absent", "timeout_ms": 2000});
    assert_eq!(
        acl_ensure(&input).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
}

#[test]
fn a_silent_incus_times_out_within_the_input_bound() {
    let fake = Fake::new(vec![Reply::Silent]);
    let mut input = acl(&fake, "present");
    input["timeout_ms"] = json!(1000);
    let started = std::time::Instant::now();
    assert_eq!(
        acl_ensure(&input).map_err(|failure| failure.code),
        Err("incus.operation_timeout")
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "bounded by timeout_ms"
    );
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

fn data() -> Value {
    json!({"type": "disk", "pool": "pool1", "source": "v1", "path": "/data"})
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

fn volume(fake: &Fake, state: &str) -> Value {
    let mut input = json!({"socket": fake.socket(), "project": "p1", "pool": "pool1", "name": "v2", "state": state, "timeout_ms": 2000});
    if state == "present" {
        input["source"] = json!({"pool": "pool1", "volume": "v1", "snapshot": "s1"});
        input["config"] = json!({"size": "1GiB"});
    }
    input
}

fn stored_volume(source: &str, used_by: Value) -> Value {
    let mut volume = json!({"name": "v2", "type": "custom", "config": {"size": "1GiB", "user.source": source, "volatile.uuid": "u"}});
    volume["used_by"] = used_by;
    volume
}

fn project(volumes: &str) -> Reply {
    ok(json!({"name": "p1", "config": {"features.storage.volumes": volumes}}))
}

fn no_operations() -> Reply {
    ok(json!({"running": []}))
}

fn copying() -> Reply {
    // As Incus lists a copy: by its description, with no resource named.
    ok(json!({"running": [{"id": "op9", "description": "Copying storage volume", "resources": {}}, {"id": "op8", "description": "Updating instance", "resources": {}}]}))
}

fn codes(result: Result<u32, Failure>) -> Result<u32, &'static str> {
    result.map_err(|failure| failure.code)
}

fn marked() -> Value {
    let mut volume = stored_volume("p1/pool1/v1/s1", json!([]));
    volume["config"]["user.source.copying"] = json!("true");
    volume
}

fn parent() -> Reply {
    ok(json!({"name": "v1", "content_type": "filesystem", "config": {"size": "512MiB"}}))
}

fn snapshot() -> Reply {
    ok(json!({"name": "s1", "config": {"size": "512MiB", "block.filesystem": "ext4", "volatile.uuid": "x", "user.source": "older"}}))
}

/// The replies of one copy that succeeds, after the source checks: the copy, its wait, the marked read, the PUT that
/// removes the mark and the final read.
fn copy_replies() -> Vec<Reply> {
    vec![queued(), finished(200), ok(marked()), ok(json!({})), ok(stored_volume("p1/pool1/v1/s1", json!([])))]
}

/// The given replies, then those of one copy that succeeds.
fn then(replies: Vec<Reply>) -> Vec<Reply> {
    replies.into_iter().chain(copy_replies()).collect()
}

fn writes(fake: &Fake) -> Vec<String> {
    fake.seen().into_iter().filter(|seen| seen.method != "GET").map(|seen| format!("{} {}", seen.method, seen.path)).collect()
}

#[test]
fn volume_present_copies_from_the_snapshot_keeping_its_settings() {
    let fake = Fake::new(then(vec![project("true"), missing(), parent(), snapshot(), missing()]));
    assert_eq!(volume_ensure(&volume(&fake, "present")), Ok(1));
    let seen = fake.seen();
    assert_eq!(seen[0].path, "/1.0/projects/p1");
    assert_eq!(seen[1].path, "/1.0/storage-pools/pool1/volumes/custom/v2?project=p1");
    assert_eq!(seen[2].path, "/1.0/storage-pools/pool1/volumes/custom/v1?project=p1");
    assert_eq!(seen[3].path, "/1.0/storage-pools/pool1/volumes/custom/v1/snapshots/s1?project=p1");
    assert_eq!((seen[5].method.as_str(), seen[5].path.as_str()), ("POST", "/1.0/storage-pools/pool1/volumes/custom?project=p1"));
    // The source's settings stay, the input's keys win, only the source's volatile keys and provenance go, and the copy
    // carries its mark until its operation succeeds.
    assert_eq!(
        seen[5].body,
        json!({"name": "v2", "type": "custom",
            "config": {"block.filesystem": "ext4", "size": "1GiB", "user.source": "p1/pool1/v1/s1", "user.source.copying": "true"},
            "source": {"type": "copy", "pool": "pool1", "name": "v1/s1", "project": "p1", "volume_only": true}})
    );
    // The mark goes only after the copy's operation succeeded, and the destination keeps its own volatile keys.
    assert_eq!((seen[8].method.as_str(), seen[8].if_match.as_deref()), ("PUT", Some("\"e1\"")));
    assert_eq!(seen[8].body, json!({"config": {"size": "1GiB", "user.source": "p1/pool1/v1/s1", "volatile.uuid": "u"}, "description": ""}));
}

#[test]
fn volume_repeat_answers_zero_and_a_changed_key_keeps_description_and_volatile_keys() {
    let fake = Fake::new(vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!([]))), parent(), snapshot(), ok(stored_volume("p1/pool1/v1/s1", json!([])))]);
    assert_eq!(volume_ensure(&volume(&fake, "present")), Ok(0));

    let mut described = stored_volume("p1/pool1/v1/s1", json!([]));
    described["description"] = json!("kept");
    described["config"]["volatile.idmap.last"] = json!("[]");
    let mut grown = described.clone();
    grown["config"]["size"] = json!("2GiB");
    let fake = Fake::new(vec![project("true"), ok(described.clone()), parent(), snapshot(), ok(described), ok(json!({})), ok(grown)]);
    let mut input = volume(&fake, "present");
    input["config"] = json!({"size": "2GiB"});
    assert_eq!(volume_ensure(&input), Ok(1));
    let put = &fake.seen()[5];
    assert_eq!((put.method.as_str(), put.if_match.as_deref()), ("PUT", Some("\"e1\"")));
    assert_eq!(
        put.body,
        json!({"config": {"size": "2GiB", "user.source": "p1/pool1/v1/s1", "volatile.uuid": "u", "volatile.idmap.last": "[]"}, "description": "kept"})
    );
}

#[test]
fn volume_marked_without_a_running_copy_is_deleted_and_copied_again() {
    // An interrupted copy: the mark, and no copy running. It is never certified; it is deleted and copied again.
    let fake = Fake::new(
        then(vec![project("true"), ok(marked()), parent(), snapshot(), no_operations(), ok(marked()), ok(json!([])), ok(json!([])), queued(), finished(200), missing(), missing()]),
    );
    assert_eq!(volume_ensure(&volume(&fake, "present")), Ok(2));
    assert_eq!(
        writes(&fake),
        [
            "DELETE /1.0/storage-pools/pool1/volumes/custom/v2?project=p1",
            "POST /1.0/storage-pools/pool1/volumes/custom?project=p1",
            "PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1",
        ]
    );

    // A copy still running is waited for, and a volume still marked afterwards is copied again too.
    let fake = Fake::new(
        then(vec![project("true"), ok(marked()), parent(), snapshot(), copying(), finished(200), ok(marked()), ok(json!([])), ok(json!([])), ok(json!({})), missing(), missing()]),
    );
    assert_eq!(volume_ensure(&volume(&fake, "present")), Ok(2));
    assert!(fake.seen()[5].path.starts_with("/1.0/operations/op9/wait?timeout="));

    // A copy that failed is gone: Incus removes it, and the order copies anew.
    let fake = Fake::new(then(vec![project("true"), ok(marked()), parent(), snapshot(), no_operations(), missing(), missing()]));
    assert_eq!(volume_ensure(&volume(&fake, "present")), Ok(1));
}

#[test]
fn volume_marked_never_answers_ok_when_the_copy_cannot_finish() {
    // A copy still running at the deadline.
    let running = || Reply::After(Duration::from_millis(400), Box::new(finished(103)));
    let fake = Fake::new(vec![project("true"), ok(marked()), parent(), snapshot(), copying(), running(), running(), running(), running()]);
    let mut input = volume(&fake, "present");
    input["timeout_ms"] = json!(1000);
    assert_eq!(codes(volume_ensure(&input)), Err("incus.copy_in_progress"));
    assert_eq!(writes(&fake), Vec::<String>::new(), "nothing written");

    // The copy again outlasts the deadline: the new copy keeps its mark, and the order refuses.
    let fake = Fake::new(vec![
        project("true"), ok(marked()), parent(), snapshot(), no_operations(), ok(marked()), ok(json!([])), ok(json!([])), ok(json!({})), missing(),
        missing(), queued(), running(), running(), running(), running(),
    ]);
    let mut input = volume(&fake, "present");
    input["timeout_ms"] = json!(1000);
    assert_eq!(codes(volume_ensure(&input)), Err("incus.copy_incomplete"));
    assert!(!writes(&fake).iter().any(|write| write.starts_with("PUT")), "the mark stays");

    // An incomplete copy that is attached or has snapshots is never deleted.
    let mut attached = marked();
    attached["used_by"] = json!(["/1.0/instances/c1?project=p1"]);
    for replies in [
        vec![project("true"), ok(marked()), parent(), snapshot(), no_operations(), ok(attached)],
        vec![project("true"), ok(marked()), parent(), snapshot(), no_operations(), ok(marked()), ok(json!(["/1.0/storage-pools/pool1/volumes/custom/v2/snapshots/s"]))],
    ] {
        let fake = Fake::new(replies);
        assert_eq!(codes(volume_ensure(&volume(&fake, "present"))), Err("incus.copy_incomplete"));
        assert_eq!(writes(&fake), Vec::<String>::new());
    }
}

/// The source checks that refuse, each with the replies after the destination read: a missing volume, a missing
/// snapshot, an ISO volume, a marked volume and a marked snapshot.
fn refused_sources() -> Vec<(Vec<Reply>, &'static str)> {
    let mut marked_parent = marked();
    marked_parent["content_type"] = json!("filesystem");
    vec![
        (vec![missing()], "incus.volume_source_missing"),
        (vec![parent(), missing()], "incus.volume_source_missing"),
        (vec![ok(json!({"name": "v1", "content_type": "iso", "config": {}}))], "incus.volume_type_unsupported"),
        (vec![ok(marked_parent)], "incus.source_incomplete"),
        (vec![parent(), ok(json!({"name": "s1", "config": {"user.source.copying": "true"}}))], "incus.source_incomplete"),
    ]
}

#[test]
fn volume_recovery_checks_the_source_before_it_deletes_the_marked_copy() {
    for (source, code) in refused_sources() {
        let fake = Fake::new([vec![project("true"), ok(marked())], source].into_iter().flatten().collect());
        assert_eq!(codes(volume_ensure(&volume(&fake, "present"))), Err(code));
        // No DELETE, no PUT: the marked destination stays as it was.
        assert_eq!(writes(&fake), Vec::<String>::new(), "{code}: the marked destination is intact");
    }
}

#[test]
fn volume_complete_destination_answers_zero_when_its_source_is_gone() {
    // The seed volume, or its snapshot, was deleted after the copy finished: the complete volume is done. It repeats 0 with
    // no write, also when a key has drifted from the input (size 1GiB stored, 2GiB asked).
    for (gone, size) in [("volume", "1GiB"), ("snapshot", "1GiB"), ("volume", "2GiB"), ("snapshot", "2GiB")] {
        let source = if gone == "volume" { vec![missing()] } else { vec![parent(), missing()] };
        let fake = Fake::new([vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!([])))], source].into_iter().flatten().collect());
        let mut input = volume(&fake, "present");
        input["config"] = json!({"size": size});
        assert_eq!(volume_ensure(&input), Ok(0), "{gone} gone, size {size}");
        assert_eq!(writes(&fake), Vec::<String>::new(), "{gone} gone, size {size}: no PUT");
    }
}

#[test]
fn volume_complete_destination_checks_the_source_before_any_write_or_ok() {
    // A source that still exists must pass the type and marked-source checks.
    for (source, code) in refused_sources().into_iter().filter(|(_, code)| *code != "incus.volume_source_missing") {
        let fake = Fake::new([vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!([])))], source].into_iter().flatten().collect());
        let mut input = volume(&fake, "present");
        input["config"] = json!({"size": "2GiB"});
        assert_eq!(codes(volume_ensure(&input)), Err(code), "{code}: never Ok");
        assert_eq!(writes(&fake), Vec::<String>::new(), "{code}: no PUT");
    }
}

#[test]
fn volume_conflicts_refuse_before_any_write_even_when_marked() {
    let mut other = marked();
    other["config"]["user.source"] = json!("p1/pool1/v9/s1");
    let mut unrecorded = marked();
    unrecorded["config"].as_object_mut().expect("an object").remove("user.source");
    for found in [stored_volume("p1/pool1/v9/s1", json!([])), json!({"name": "v2", "config": {}, "used_by": []}), other, unrecorded] {
        let fake = Fake::new(vec![project("true"), ok(found)]);
        assert_eq!(codes(volume_ensure(&volume(&fake, "present"))), Err("incus.volume_source_conflict"));
        assert_eq!(fake.seen().len(), 2, "only reads");
    }
}

#[test]
fn volume_refuses_a_marked_source_and_iso_volumes_before_creating() {
    let mut marked_parent = marked();
    marked_parent["content_type"] = json!("filesystem");
    let mut marked_snapshot = json!({"name": "s1", "config": {"user.source.copying": "true"}});
    marked_snapshot["config"]["size"] = json!("1GiB");
    for (replies, code) in [
        (vec![project("true"), missing(), ok(marked_parent)], "incus.source_incomplete"),
        (vec![project("true"), missing(), parent(), ok(marked_snapshot)], "incus.source_incomplete"),
        (vec![project("true"), missing(), ok(json!({"name": "v1", "content_type": "iso", "config": {}}))], "incus.volume_type_unsupported"),
        (vec![project("true"), ok(json!({"name": "v2", "content_type": "iso", "config": {"user.source": "p1/pool1/v1/s1"}}))], "incus.volume_type_unsupported"),
    ] {
        let fake = Fake::new(replies);
        assert_eq!(codes(volume_ensure(&volume(&fake, "present"))), Err(code));
        assert_eq!(writes(&fake), Vec::<String>::new(), "{code}: nothing created");
    }
    let fake = Fake::new(vec![project("true"), ok(json!({"name": "v2", "content_type": "iso", "config": {}, "used_by": []}))]);
    assert_eq!(codes(volume_ensure(&volume(&fake, "absent"))), Err("incus.volume_type_unsupported"));
}

#[test]
fn volume_refuses_a_project_that_keeps_its_volumes_in_default() {
    for state in ["present", "absent"] {
        let fake = Fake::new(vec![project("false")]);
        assert_eq!(codes(volume_ensure(&volume(&fake, state))), Err("incus.project_storage_not_owned"));
        assert_eq!(fake.seen().len(), 1, "only the project read");
    }
    // A source in another project must own its volumes too.
    let fake = Fake::new(vec![project("true"), project("false")]);
    let mut input = volume(&fake, "present");
    input["source"]["project"] = json!("p2");
    assert_eq!(codes(volume_ensure(&input)), Err("incus.project_storage_not_owned"));
    assert_eq!(fake.seen()[1].path, "/1.0/projects/p2");
}

fn volume_snapshot(fake: &Fake, state: &str) -> Value {
    json!({
        "socket": fake.socket(),
        "project": "p1",
        "pool": "pool1",
        "type": "custom",
        "volume": "spare",
        "name": "2026-11-28T13:00:00Z",
        "state": state,
        "timeout_ms": 5000
    })
}

/// Incus lists the create with the snapshot URL path-escaped, so a `:` in the name stays a `:`.
fn snapshot_create(id: &str, snapshot: &str) -> Value {
    json!({
        "id": id,
        "description": "Creating storage volume snapshot",
        "resources": {"storage_volume_snapshots": [format!("/1.0/storage-pools/pool1/volumes/custom/spare/snapshots/{snapshot}?project=p1")]}
    })
}

#[test]
fn a_pending_volume_snapshot_create_that_fails_is_not_converged() {
    let name = "2026-11-28T13:00:00Z";
    let fake = Fake::new(vec![
        project("true"),
        ok(json!({"name": name})),
        ok(json!({"running": [
            snapshot_create("op8", "other"),
            snapshot_create("op1", name),
            json!({"id": "op9", "description": "Updating instance", "resources": {}})
        ]})),
        finished(400),
    ]);
    assert_eq!(codes(volume_snapshot_ensure(&volume_snapshot(&fake, "present"))), Err("incus.api_failed"));
    let seen = fake.seen();
    assert_eq!(seen.len(), 4, "the failed create is waited, and nothing is written");
    assert!(seen.iter().all(|call| call.method == "GET"));
    assert_eq!(seen[0].path, "/1.0/projects/p1");
    assert_eq!(seen[2].path, "/1.0/operations?project=p1&recursion=1");
    assert!(seen[3].path.starts_with("/1.0/operations/op1/wait?timeout="), "{}", seen[3].path);
}

#[test]
fn a_pending_volume_snapshot_create_that_succeeds_is_converged_only_afterwards() {
    let name = "2026-11-28T13:00:00Z";
    let fake = Fake::new(vec![
        project("true"),
        ok(json!({"name": name})),
        ok(json!({"running": [snapshot_create("op1", name)]})),
        finished(200),
        ok(json!({"name": name})),
    ]);
    assert_eq!(volume_snapshot_ensure(&volume_snapshot(&fake, "present")), Ok(0));
    let seen = fake.seen();
    assert_eq!(seen.len(), 5);
    assert!(seen.iter().all(|call| call.method == "GET"));
    assert!(seen[3].path.starts_with("/1.0/operations/op1/wait?timeout="));
    assert!(seen[4].path.contains("/snapshots/"), "{}", seen[4].path);
}

#[test]
fn volume_from_another_source_refuses_and_is_never_written() {
    for found in [stored_volume("p1/pool1/v9/s1", json!([])), json!({"name": "v2", "config": {}, "used_by": []})] {
        let fake = Fake::new(vec![project("true"), ok(found)]);
        assert_eq!(codes(volume_ensure(&volume(&fake, "present"))), Err("incus.volume_source_conflict"));
        assert_eq!(fake.seen().len(), 2, "only reads");
    }
}

#[test]
fn volume_with_a_missing_source_refuses() {
    let fake = Fake::new(vec![project("true"), missing(), missing()]);
    assert_eq!(codes(volume_ensure(&volume(&fake, "present"))), Err("incus.volume_source_missing"));
    assert_eq!(fake.seen().len(), 3);
    let fake = Fake::new(vec![project("true"), missing(), parent(), missing()]);
    assert_eq!(codes(volume_ensure(&volume(&fake, "present"))), Err("incus.volume_source_missing"));
    assert_eq!(writes(&fake), Vec::<String>::new());
}

#[test]
fn volume_absent_deletes_exactly_that_unused_volume() {
    let fake = Fake::new(vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!([]))), ok(json!([])), ok(json!([])), queued(), finished(200), missing()]);
    assert_eq!(volume_ensure(&volume(&fake, "absent")), Ok(1));
    let seen = fake.seen();
    assert_eq!(seen[2].path, "/1.0/storage-pools/pool1/volumes/custom/v2/snapshots?project=p1");
    assert_eq!(seen[3].path, "/1.0/storage-pools/pool1/volumes/custom/v2/backups?project=p1");
    assert_eq!((seen[4].method.as_str(), seen[4].path.as_str()), ("DELETE", "/1.0/storage-pools/pool1/volumes/custom/v2?project=p1"));
    // A DELETE carries no body: Incus answers without reading one, and an unread body resets the connection.
    assert_eq!(seen[4].length, 0);

    let fake = Fake::new(vec![project("true"), missing()]);
    assert_eq!(volume_ensure(&volume(&fake, "absent")), Ok(0));
}

#[test]
fn volume_absent_refuses_while_used_copied_or_holding_snapshots_or_backups() {
    let stored = || ok(stored_volume("p1/pool1/v1/s1", json!([])));
    let cases = [
        (vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!(["/1.0/instances/c1?project=p1"])))], "incus.volume_in_use"),
        (vec![project("true"), ok(marked()), copying()], "incus.copy_in_progress"),
        (vec![project("true"), stored(), ok(json!(["/1.0/storage-pools/pool1/volumes/custom/v2/snapshots/s1"]))], "incus.volume_has_snapshots"),
        (vec![project("true"), stored(), ok(json!([])), ok(json!(["/1.0/storage-pools/pool1/volumes/custom/v2/backups/b1"]))], "incus.volume_has_backups"),
    ];
    for (replies, code) in cases {
        let fake = Fake::new(replies);
        assert_eq!(codes(volume_ensure(&volume(&fake, "absent"))), Err(code));
        assert!(fake.seen().iter().all(|seen| seen.method == "GET"), "{code}: nothing deleted");
    }
}

#[test]
fn volume_refusals_before_any_request() {
    let fake = Fake::new(vec![]);
    let base = volume(&fake, "present");
    let mut cases = Vec::new();
    let mut no_source = base.clone();
    no_source.as_object_mut().expect("an object").remove("source");
    cases.push(no_source);
    let mut own = base.clone();
    own["source"] = json!({"pool": "pool1", "volume": "v2"});
    cases.push(own);
    for config in [json!({"user.source": "x"}), json!({"user.source.copying": "x"}), json!({"size": " 1GiB"}), json!({"size": ""})] {
        let mut odd = base.clone();
        odd["config"] = config;
        cases.push(odd);
    }
    let mut unknown = base.clone();
    unknown["source"]["argv"] = json!(["incus"]);
    cases.push(unknown);
    let mut absent = base;
    absent["state"] = json!("absent");
    cases.push(absent);
    for input in cases {
        assert_eq!(codes(volume_ensure(&input)), Err("incus.input_invalid"), "{input}");
    }
    assert!(fake.seen().is_empty());
}

#[test]
fn device_refuses_a_dependent_disk_and_padded_values() {
    let fake = Fake::new(vec![]);
    for config in [json!({"type": "disk", "pool": "pool1", "source": "v1", "path": "/data", "dependent": "true"}), json!({"type": "disk", "path": "/data "}), json!({"type": "disk", "path": ""})] {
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
        assert_eq!(codes(device_ensure(&device(&fake, state))), Err("incus.device_dependent"));
        assert_eq!(fake.seen().len(), 1);
    }
}

#[test]
fn acl_refuses_forms_incus_would_store_otherwise() {
    let fake = Fake::new(vec![]);
    for (field, value) in [("destination", "10.0.0.1, 10.0.0.2"), ("destination", "10.0.0.1,"), ("destination_port", " 443"), ("protocol", "tcp "), ("description", "padded ")] {
        let mut input = acl(&fake, "present");
        input["egress"][0][field] = json!(value);
        assert_eq!(codes(acl_ensure(&input)), Err("incus.input_invalid"), "{field}");
    }
    let mut input = acl(&fake, "present");
    input["config"] = json!({"user.note": ""});
    assert_eq!(codes(acl_ensure(&input)), Err("incus.input_invalid"));
    assert!(fake.seen().is_empty());
}

#[test]
fn an_answer_in_fragments_cannot_stretch_the_deadline() {
    let fake = Fake::new(vec![Reply::Drip(Duration::from_millis(50), json!({"type": "sync", "metadata": stored_acl(json!([]))}))]);
    let mut input = acl(&fake, "present");
    input["timeout_ms"] = json!(1000);
    let started = std::time::Instant::now();
    assert_eq!(codes(acl_ensure(&input)), Err("incus.operation_timeout"));
    assert!(started.elapsed() < Duration::from_millis(1500), "one wall-clock deadline: {:?}", started.elapsed());
}

fn custom_volume() -> Reply {
    let mut volume = stored_volume("p1/pool1/v1/s1", json!([]));
    volume["content_type"] = json!("filesystem");
    ok(volume)
}

#[test]
fn volume_absent_with_snapshots_deletes_the_volume_with_them() {
    let fake = Fake::new(vec![project("true"), custom_volume(), queued(), finished(200), missing()]);
    let mut input = volume(&fake, "absent");
    input["with_snapshots"] = json!(true);
    assert_eq!(codes(volume_ensure(&input)), Ok(1));
    // No snapshot or backup list: Incus's DELETE takes them with the volume.
    assert_eq!(writes(&fake), ["DELETE /1.0/storage-pools/pool1/volumes/custom/v2?project=p1"]);
    assert_eq!(fake.seen().len(), 5);
}

#[test]
fn volume_absent_with_snapshots_deletes_nothing_of_a_volume_in_use_or_being_copied() {
    // The fresh read decides: a volume an instance or a profile uses, or one marked while a copy runs, refuses before any
    // DELETE, so none of its snapshots goes.
    let cases = [
        (vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!(["/1.0/instances/c1?project=p1"])))], "incus.volume_in_use"),
        (vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!(["/1.0/profiles/p?project=p1"])))], "incus.volume_in_use"),
        (vec![project("true"), ok(marked()), copying()], "incus.copy_in_progress"),
    ];
    for (replies, code) in cases {
        let fake = Fake::new(replies);
        let mut input = volume(&fake, "absent");
        input["with_snapshots"] = json!(true);
        assert_eq!(codes(volume_ensure(&input)), Err(code));
        assert!(fake.seen().iter().all(|seen| seen.method == "GET"), "{code}: nothing deleted");
    }
    // Incus refusing the DELETE itself, such as for a use that began after the read: the refusal, and no other request.
    let fake = Fake::new(vec![project("true"), custom_volume(), Reply::Json(400, json!({"type": "error", "error_code": 400, "error": "Storage volume is in use"}))]);
    let mut input = volume(&fake, "absent");
    input["with_snapshots"] = json!(true);
    assert_eq!(codes(volume_ensure(&input)), Err("incus.api_failed"));
    assert_eq!(fake.seen().len(), 3);
}

#[test]
fn volume_absent_without_with_snapshots_answers_unchanged_and_present_refuses_it() {
    // A volume with snapshots still refuses, and nothing is deleted.
    let fake = Fake::new(vec![project("true"), custom_volume(), ok(json!(["/1.0/storage-pools/pool1/volumes/custom/v2/snapshots/s1"]))]);
    assert_eq!(codes(volume_ensure(&volume(&fake, "absent"))), Err("incus.volume_has_snapshots"));
    assert!(fake.seen().iter().all(|seen| seen.method == "GET"));
    // An unknown input refuses: the dataset repair is no input.
    let fake = Fake::new(vec![]);
    let mut input = volume(&fake, "absent");
    input["repair_datasets"] = json!(true);
    assert_eq!(codes(volume_ensure(&input)), Err("incus.input_invalid"));

    let fake = Fake::new(vec![]);
    let mut input = volume(&fake, "present");
    input["with_snapshots"] = json!(true);
    assert_eq!(codes(volume_ensure(&input)), Err("incus.input_invalid"));
    assert!(fake.seen().is_empty());
}

fn listing(fake: &Fake, prefix: Option<&str>) -> Value {
    let mut input = json!({"socket": fake.socket(), "project": "p1", "pool": "pool1", "timeout_ms": 2000});
    if let Some(prefix) = prefix {
        input["name_prefix"] = json!(prefix);
    }
    input
}

#[test]
fn volume_list_answers_each_volume_type_and_name_and_filters_by_prefix() {
    let urls = json!([
        "/1.0/storage-pools/pool1/volumes/container/c1?project=p1",
        "/1.0/storage-pools/pool1/volumes/custom/inner-12?project=p1",
        "/1.0/storage-pools/pool1/volumes/custom/spare-inner-12-seed-ab12?project=p1",
        "/1.0/storage-pools/pool1/volumes/image/0b12"
    ]);
    let fake = Fake::new(vec![ok(urls.clone())]);
    let all = volume_list(&listing(&fake, None)).expect("a list");
    assert_eq!(
        json!(all),
        json!({"volumes": [
            {"type": "container", "name": "c1"},
            {"type": "custom", "name": "inner-12"},
            {"type": "custom", "name": "spare-inner-12-seed-ab12"},
            {"type": "image", "name": "0b12"}
        ]})
    );
    // One read, of the pool's volumes for the project: no project read, so nothing hides what Incus lists.
    assert_eq!(fake.seen().len(), 1);
    assert_eq!(fake.seen()[0].path, "/1.0/storage-pools/pool1/volumes?project=p1");

    let fake = Fake::new(vec![ok(urls)]);
    let some = volume_list(&listing(&fake, Some("spare-inner-12-"))).expect("a list");
    assert_eq!(json!(some), json!({"volumes": [{"type": "custom", "name": "spare-inner-12-seed-ab12"}]}));

    let fake = Fake::new(vec![ok(Value::Null)]);
    assert_eq!(json!(volume_list(&listing(&fake, None)).expect("a list")), json!({"volumes": []}));
}

#[test]
fn volume_list_decodes_each_name_and_matches_the_prefix_on_the_decoded_name() {
    // As Incus lists `a#b%c;d` and `seed%41`: percent-encoded.
    let urls = json!(["/1.0/storage-pools/pool1/volumes/custom/a%23b%25c%3Bd?project=p1", "/1.0/storage-pools/pool1/volumes/custom/seed%2541?project=p1", "/1.0/storage-pools/pool1/volumes/custom/caf%C3%A9?project=p1"]);
    let fake = Fake::new(vec![ok(urls.clone())]);
    assert_eq!(
        json!(volume_list(&listing(&fake, None)).expect("a list")),
        json!({"volumes": [{"type": "custom", "name": "a#b%c;d"}, {"type": "custom", "name": "seed%41"}, {"type": "custom", "name": "café"}]})
    );
    for (prefix, name) in [("a#b%", "a#b%c;d"), ("seed%4", "seed%41"), ("caf\u{e9}", "café")] {
        let fake = Fake::new(vec![ok(urls.clone())]);
        assert_eq!(json!(volume_list(&listing(&fake, Some(prefix))).expect("a list")), json!({"volumes": [{"type": "custom", "name": name}]}), "{prefix}");
    }
    // The prefix is not matched against the encoded form.
    let fake = Fake::new(vec![ok(urls)]);
    assert_eq!(json!(volume_list(&listing(&fake, Some("a%23"))).expect("a list")), json!({"volumes": []}));
}

#[test]
fn volume_list_reports_a_projects_containers_without_its_own_custom_volumes() {
    // A project without `features.storage.volumes`: Incus lists its container with the project and the default project's
    // custom volumes without it. The list answers both, as Incus lists them, and reads no project first.
    let fake = Fake::new(vec![ok(json!(["/1.0/storage-pools/pool1/volumes/container/c1?project=p1", "/1.0/storage-pools/pool1/volumes/custom/shared"]))]);
    assert_eq!(
        json!(volume_list(&listing(&fake, None)).expect("a list")),
        json!({"volumes": [{"type": "container", "name": "c1"}, {"type": "custom", "name": "shared"}]})
    );
    assert!(fake.seen().iter().all(|seen| seen.path.starts_with("/1.0/storage-pools/")));
}

#[test]
fn volume_list_refuses_its_input_and_a_foreign_or_broken_url() {
    for bad in [json!({"name_prefix": "a/b"}), json!({"name_prefix": ""}), json!({"name_prefix": "a b"}), json!({"name_prefix": "a\u{7}"}), json!({"pool": "../x"}), json!({"recursion": 1})] {
        let fake = Fake::new(vec![]);
        let mut input = listing(&fake, None);
        for (key, value) in bad.as_object().expect("an object") {
            input[key] = value.clone();
        }
        assert_eq!(volume_list(&input).map_err(|failure| failure.code), Err("incus.input_invalid"), "{bad}");
        assert!(fake.seen().is_empty());
    }
    for url in [
        "/1.0/storage-pools/pool2/volumes/custom/v1?project=p1",
        "/1.0/storage-pools/pool1/volumes/custom/v1?project=p2",
        "/1.0/storage-pools/pool1/volumes/custom",
        "/1.0/storage-pools/pool1/volumes/custom/a%2Fb",
        "/1.0/storage-pools/pool1/volumes/custom/a%2",
        "/1.0/storage-pools/pool1/volumes/custom/a%+1",
        "/1.0/storage-pools/pool1/volumes/custom/a%FF",
        "/1.0/storage-pools/pool1/volumes/custom/%2E%2E",
    ] {
        let fake = Fake::new(vec![ok(json!([url]))]);
        assert_eq!(volume_list(&listing(&fake, None)).map_err(|failure| failure.code), Err("incus.api_failed"), "{url}");
    }
    let fake = Fake::new(vec![missing()]);
    assert_eq!(volume_list(&listing(&fake, None)).map_err(|failure| failure.code), Err("incus.api_failed"));
}

/// A spare as the Gateway leaves one: a complete copy of the same snapshot, unused.
fn spare(source: &str) -> Value {
    json!({"name": "spare-1", "type": "custom", "content_type": "filesystem", "config": {"size": "1GiB", "user.source": source, "volatile.uuid": "w"}, "used_by": []})
}

fn taking(fake: &Fake) -> Value {
    let mut input = volume(fake, "present");
    input["take_from"] = json!("spare-1");
    input
}

#[test]
fn volume_take_renames_a_spare_of_the_same_source_and_copies_nothing() {
    let fake = Fake::new(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), queued(), finished(200), ok(stored_volume("p1/pool1/v1/s1", json!([])))]);
    assert_eq!(volume_ensure(&taking(&fake)), Ok(1));
    let seen = fake.seen();
    assert_eq!(seen[2].path, "/1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1");
    assert_eq!((seen[3].method.as_str(), seen[3].path.as_str()), ("POST", "/1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1"));
    assert_eq!(seen[3].body, json!({"name": "v2"}));
    assert_eq!(seen[5].path, "/1.0/storage-pools/pool1/volumes/custom/v2?project=p1", "read back under its new name");
    assert_eq!(writes(&fake), ["POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1"], "one rename, no copy");
}

#[test]
fn volume_take_sets_a_differing_key_after_the_rename() {
    let mut grown = stored_volume("p1/pool1/v1/s1", json!([]));
    grown["config"]["size"] = json!("2GiB");
    let fake = Fake::new(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), ok(json!({})), ok(stored_volume("p1/pool1/v1/s1", json!([]))), ok(json!({})), ok(grown)]);
    let mut input = taking(&fake);
    input["config"] = json!({"size": "2GiB"});
    assert_eq!(volume_ensure(&input), Ok(2), "the rename and the key");
    assert_eq!(writes(&fake), ["POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1", "PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1"]);
}

#[test]
fn volume_take_copies_when_the_spare_is_missing_or_not_a_complete_unused_copy_of_the_same_source() {
    let mut marked_spare = spare("p1/pool1/v1/s1");
    marked_spare["config"]["user.source.copying"] = json!("true");
    let mut used_spare = spare("p1/pool1/v1/s1");
    used_spare["used_by"] = json!(["/1.0/instances/c1?project=p1"]);
    let mut iso_spare = spare("p1/pool1/v1/s1");
    iso_spare["content_type"] = json!("iso");
    let mut unrecorded = spare("p1/pool1/v1/s1");
    unrecorded["config"].as_object_mut().expect("a map").remove("user.source");
    for found in [missing(), ok(spare("p1/pool1/v1/s0")), ok(spare("p1/pool1/v9")), ok(marked_spare), ok(used_spare), ok(iso_spare), ok(unrecorded)] {
        let fake = Fake::new(then(vec![project("true"), missing(), found, missing(), parent(), snapshot(), missing()]));
        assert_eq!(volume_ensure(&taking(&fake)), Ok(1));
        assert_eq!(fake.seen()[2].path, "/1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1");
        assert_eq!(
            writes(&fake),
            ["POST /1.0/storage-pools/pool1/volumes/custom?project=p1", "PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1"],
            "a copy from the source, the spare untouched"
        );
    }
}

#[test]
fn volume_take_on_an_existing_volume_reads_no_spare_and_a_repeat_answers_zero() {
    let fake = Fake::new(vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!([])))]);
    assert_eq!(volume_ensure(&taking(&fake)), Ok(0));
    assert!(fake.seen().iter().all(|seen| !seen.path.contains("spare-1") && !seen.path.contains("/v1")), "neither the spare nor the source is read");
    assert!(writes(&fake).is_empty(), "a repeat writes nothing");
    // An existing volume from another source still refuses, before the spare is read.
    let fake = Fake::new(vec![project("true"), ok(stored_volume("p1/pool1/v9", json!([])))]);
    assert_eq!(codes(volume_ensure(&taking(&fake))), Err("incus.volume_source_conflict"));
    assert!(writes(&fake).is_empty(), "a refusal writes nothing");
}

#[test]
fn volume_take_copies_when_another_order_took_the_spare_first() {
    // The spare qualifies when read, but its rename finds it gone: the destination is still missing, so the source is copied.
    let gone = Reply::Json(404, json!({"type": "error", "error_code": 404, "error": "Storage pool volume not found"}));
    // After the refusal: the destination and the spare are both gone, then the copy's own reads.
    let fake = Fake::new(then(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), gone, missing(), missing(), missing(), parent(), snapshot(), missing()]));
    assert_eq!(volume_ensure(&taking(&fake)), Ok(1));
    assert_eq!(
        writes(&fake),
        [
            "POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1",
            "POST /1.0/storage-pools/pool1/volumes/custom?project=p1",
            "PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1"
        ]
    );
    // When another order placed the destination meanwhile, it is taken as it is when it records this source, and refused
    // when it records another.
    let exists = Reply::Json(409, json!({"type": "error", "error_code": 409, "error": "exists"}));
    let fake = Fake::new(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), exists, ok(stored_volume("p1/pool1/v1/s1", json!([]))), ok(stored_volume("p1/pool1/v1/s1", json!([])))]);
    assert_eq!(volume_ensure(&taking(&fake)), Ok(1), "a destination with the spare's provenance is the rename landed");
    let exists = Reply::Json(409, json!({"type": "error", "error_code": 409, "error": "exists"}));
    let fake = Fake::new(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), exists, ok(stored_volume("p1/pool1/v9", json!([]))), ok(stored_volume("p1/pool1/v9", json!([])))]);
    assert_eq!(codes(volume_ensure(&taking(&fake))), Err("incus.volume_source_conflict"));
}

#[test]
fn volume_take_fails_a_rename_still_running_at_the_deadline() {
    let running = || Reply::After(Duration::from_millis(600), Box::new(ok(json!({"status_code": 103, "status": "Running"}))));
    let fake = Fake::new(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), queued(), running(), running()]);
    let mut input = taking(&fake);
    input["timeout_ms"] = json!(1000);
    assert_eq!(codes(volume_ensure(&input)), Err("incus.operation_timeout"));
}

#[test]
fn volume_take_never_accepts_a_missing_marked_or_foreign_destination_after_its_rename() {
    let mut marked_destination = stored_volume("p1/pool1/v1/s1", json!([]));
    marked_destination["config"]["user.source.copying"] = json!("true");
    let mut renamed_wrong = stored_volume("p1/pool1/v1/s1", json!([]));
    renamed_wrong["name"] = json!("spare-1");
    for after in [missing(), ok(marked_destination), ok(stored_volume("p1/pool1/v9", json!([]))), ok(renamed_wrong)] {
        let fake = Fake::new(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), ok(json!({})), after]);
        assert_eq!(codes(volume_ensure(&taking(&fake))), Err("incus.not_converged"));
        assert_eq!(writes(&fake), ["POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1"], "no copy after a rename");
    }
}

#[test]
fn volume_take_repeat_after_an_interrupted_rename_finishes_the_keys_with_the_source_gone() {
    // The rename ran, the key did not: the repeat finds the destination complete, reads neither the spare nor the source,
    // and sets the key.
    let mut grown = stored_volume("p1/pool1/v1/s1", json!([]));
    grown["config"]["size"] = json!("2GiB");
    let fake = Fake::new(vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!([]))), ok(json!({})), ok(grown)]);
    let mut input = taking(&fake);
    input["config"] = json!({"size": "2GiB"});
    assert_eq!(volume_ensure(&input), Ok(1));
    assert_eq!(writes(&fake), ["PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1"]);
    // A key that does not read back fails.
    let fake = Fake::new(vec![project("true"), ok(stored_volume("p1/pool1/v1/s1", json!([]))), ok(json!({})), ok(stored_volume("p1/pool1/v1/s1", json!([])))]);
    let mut input = taking(&fake);
    input["config"] = json!({"size": "2GiB"});
    assert_eq!(codes(volume_ensure(&input)), Err("incus.not_converged"));
}

#[test]
fn volume_take_refuses_a_marked_or_iso_source_on_every_run_that_copies_and_reads_none_when_it_renames() {
    let mut iso = parent();
    if let Reply::Json(_, body) = &mut iso {
        body["metadata"]["content_type"] = json!("iso");
    }
    let marked_source = ok(json!({"name": "v1", "content_type": "filesystem", "config": {"user.source.copying": "true"}}));
    for (source, code) in [(iso, "incus.volume_type_unsupported"), (marked_source, "incus.source_incomplete")] {
        // The first run and a repeat both copy, since no spare qualifies, and both refuse before any write.
        let fake = Fake::new(vec![project("true"), missing(), missing(), missing(), source]);
        assert_eq!(codes(volume_ensure(&taking(&fake))), Err(code));
        assert!(writes(&fake).is_empty(), "a refusal writes nothing");
    }
    // A run that renames reads no source, and neither does its repeat.
    let fake = Fake::new(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), ok(json!({})), ok(stored_volume("p1/pool1/v1/s1", json!([])))]);
    assert_eq!(volume_ensure(&taking(&fake)), Ok(1));
    assert!(fake.seen().iter().all(|seen| !seen.path.contains("/custom/v1")), "the source stays unread");
}

#[test]
fn volume_take_takes_any_name_incus_admits_and_encodes_it() {
    let fingerprint = "0b121a91976b4101a5dabf56cf8198d19fa119e617f235fec562f84e56b55155";
    for (take, path) in [
        ("spare#1:a", "spare%231%3Aa".to_owned()),
        (fingerprint, fingerprint.to_owned()),
        ("a%41", "a%2541".to_owned()),
    ] {
        let fake = Fake::new(vec![project("true"), missing(), missing(), missing(), parent(), snapshot(), missing()].into_iter().chain(copy_replies()).collect());
        let mut input = taking(&fake);
        input["take_from"] = json!(take);
        assert_eq!(volume_ensure(&input), Ok(1), "{take}");
        assert_eq!(fake.seen()[2].path, format!("/1.0/storage-pools/pool1/volumes/custom/{path}?project=p1"), "{take}");
    }
    let fake = Fake::new(vec![]);
    for take in ["a b", "a/b", ".", "a\u{7}", &"x".repeat(256)] {
        let mut input = taking(&fake);
        input["take_from"] = json!(take);
        assert_eq!(codes(volume_ensure(&input)), Err("incus.input_invalid"), "{take}");
    }
    assert!(fake.seen().is_empty(), "no request before the input is valid");
}

#[test]
fn volume_take_refuses_its_input_before_any_request() {
    let fake = Fake::new(vec![]);
    let socket = fake.socket();
    for take in [json!("v2"), json!("v1"), json!("a/b"), json!(".."), json!(""), json!(null), json!(7)] {
        let mut input = taking(&fake);
        input["take_from"] = take.clone();
        // `v1` is the source volume itself only when the source is a volume, not one of its snapshots.
        if take == json!("v1") {
            input["source"] = json!({"pool": "pool1", "volume": "v1"});
        }
        assert_eq!(codes(volume_ensure(&input)), Err("incus.input_invalid"), "{take}");
    }
    let absent = json!({"socket": socket, "project": "p1", "pool": "pool1", "name": "v2", "state": "absent", "timeout_ms": 2000, "take_from": "spare-1"});
    assert_eq!(codes(volume_ensure(&absent)), Err("incus.input_invalid"), "absent takes no take_from");
    assert!(fake.seen().is_empty());
}

#[test]
fn volume_without_take_from_sends_the_same_requests_as_before() {
    let replies = || then(vec![project("true"), missing(), parent(), snapshot(), missing()]);
    let fake = Fake::new(replies());
    assert_eq!(volume_ensure(&volume(&fake, "present")), Ok(1));
    let paths: Vec<(String, String, Value)> = fake.seen().into_iter().map(|seen| (seen.method, seen.path, seen.body)).collect();
    assert_eq!(
        paths.iter().map(|(method, path, _)| format!("{method} {path}")).collect::<Vec<_>>(),
        [
            "GET /1.0/projects/p1",
            "GET /1.0/storage-pools/pool1/volumes/custom/v2?project=p1",
            "GET /1.0/storage-pools/pool1/volumes/custom/v1?project=p1",
            "GET /1.0/storage-pools/pool1/volumes/custom/v1/snapshots/s1?project=p1",
            "GET /1.0/storage-pools/pool1/volumes/custom/v2?project=p1",
            "POST /1.0/storage-pools/pool1/volumes/custom?project=p1",
            "GET /1.0/operations/op1/wait?timeout=1",
            "GET /1.0/storage-pools/pool1/volumes/custom/v2?project=p1",
            "PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1",
            "GET /1.0/storage-pools/pool1/volumes/custom/v2?project=p1",
        ]
    );
}

fn pool_order(fake: &Fake) -> Value {
    json!({"socket": fake.socket(), "pool": "pool1", "timeout_ms": 2000})
}

#[test]
fn pool_read_answers_the_driver_and_config_of_one_pool() {
    for (driver, config) in [
        ("zfs", json!({"source": "tank/incus", "zfs.pool_name": "tank/incus", "volume.size": "20GiB"})),
        ("btrfs", json!({"source": "/srv/inner-pool/pool", "volatile.initial_source": "/srv/inner-pool/pool"})),
        ("dir", json!({})),
    ] {
        let fake = Fake::new(vec![ok(json!({"name": "pool1", "driver": driver, "config": config, "status": "Created", "used_by": ["/1.0/instances/c1"]}))]);
        let read = pool_read(&pool_order(&fake)).expect("a read");
        assert_eq!(json!(read), json!({"driver": driver, "config": config}));
        assert_eq!(fake.seen().iter().map(|seen| (seen.method.as_str(), seen.path.as_str())).collect::<Vec<_>>(), [("GET", "/1.0/storage-pools/pool1")]);
    }
}

#[test]
fn pool_read_fails_a_missing_pool_and_an_answer_without_the_fields_read() {
    let fake = Fake::new(vec![missing()]);
    assert_eq!(pool_read(&pool_order(&fake)).map_err(|failure| failure.code), Err("incus.pool_missing"));
    for answer in [
        json!({"name": "pool2", "driver": "zfs", "config": {}}),
        json!({"name": "pool1", "config": {}}),
        json!({"name": "pool1", "driver": 1, "config": {}}),
        json!({"name": "pool1", "driver": "zfs"}),
        json!({"name": "pool1", "driver": "zfs", "config": {"size": 7}}),
    ] {
        let fake = Fake::new(vec![ok(answer.clone())]);
        assert_eq!(pool_read(&pool_order(&fake)).map_err(|failure| failure.code), Err("incus.api_failed"), "{answer}");
    }
    let fake = Fake::new(vec![Reply::Json(500, json!({"type": "error", "error_code": 500, "error": "boom"}))]);
    assert_eq!(pool_read(&pool_order(&fake)).map_err(|failure| failure.code), Err("incus.api_failed"));
}

#[test]
fn pool_read_refuses_its_input_before_any_request() {
    let fake = Fake::new(vec![]);
    for (field, value) in [("pool", json!("a/b")), ("pool", json!("")), ("timeout_ms", json!(999)), ("timeout_ms", json!(600_001)), ("socket", json!("relative")), ("project", json!("p1")), ("command", json!("ls"))] {
        let mut input = pool_order(&fake);
        input[field] = value.clone();
        assert_eq!(pool_read(&input).map_err(|failure| failure.code), Err("incus.input_invalid"), "{field} {value}");
    }
    assert!(fake.seen().is_empty());
}

fn volume_read_order(fake: &Fake) -> Value {
    json!({"socket": fake.socket(), "project": "p1", "pool": "pool1", "type": "custom", "name": "inner-1", "timeout_ms": 2000})
}

const VOLUME: &str = "/1.0/storage-pools/pool1/volumes/custom/inner-1";

fn read_volume() -> Value {
    json!({"name": "inner-1", "type": "custom", "description": "", "content_type": "filesystem", "project": "p1",
        "config": {"user.seed_take": "take-7", "zfs.delegate": "true", "volatile.uuid": "u"},
        "used_by": ["/1.0/instances/c1?project=p1"]})
}

#[test]
fn volume_read_answers_the_volume_and_each_snapshot_one_at_a_time() {
    let fake = Fake::new(vec![
        ok(read_volume()),
        ok(json!([format!("{VOLUME}/snapshots/take-7?project=p1"), format!("{VOLUME}/snapshots/a%41#b?project=p1")])),
        ok(json!({"name": "take-7", "created_at": "2026-11-30T09:00:00Z", "config": {}})),
        ok(json!({"name": "a%41#b", "created_at": "2026-11-30T09:01:00Z", "config": {}})),
    ]);
    let read = volume_read(&volume_read_order(&fake)).expect("a read");
    assert_eq!(
        json!(read),
        json!({"state": "present", "description": "", "config": {"user.seed_take": "take-7", "volatile.uuid": "u", "zfs.delegate": "true"},
            "used_by": ["/1.0/instances/c1?project=p1"],
            "snapshots": [{"name": "take-7", "created_at": "2026-11-30T09:00:00Z"}, {"name": "a%41#b", "created_at": "2026-11-30T09:01:00Z"}]})
    );
    // Incus unescapes a volume snapshot's name once, so `a%41#b` goes encoded once.
    assert_eq!(
        fake.seen().iter().map(|seen| seen.path.clone()).collect::<Vec<_>>(),
        [
            format!("{VOLUME}?project=p1"),
            format!("{VOLUME}/snapshots?project=p1"),
            format!("{VOLUME}/snapshots/take-7?project=p1"),
            format!("{VOLUME}/snapshots/a%2541%23b?project=p1"),
        ]
    );
    assert!(fake.seen().iter().all(|seen| seen.method == "GET"), "it only reads");
}

#[test]
fn volume_read_answers_absent_and_a_container_volume_without_snapshots() {
    let fake = Fake::new(vec![missing()]);
    assert_eq!(json!(volume_read(&volume_read_order(&fake)).expect("a read")), json!({"state": "absent"}));
    assert_eq!(fake.seen().len(), 1);

    let fake = Fake::new(vec![ok(json!({"name": "c1", "type": "container", "description": "d", "config": {}, "used_by": null})), ok(Value::Null)]);
    let mut order = volume_read_order(&fake);
    order["type"] = json!("container");
    order["name"] = json!("c1");
    assert_eq!(json!(volume_read(&order).expect("a read")), json!({"state": "present", "description": "d", "config": {}, "used_by": [], "snapshots": []}));
    assert_eq!(fake.seen()[0].path, "/1.0/storage-pools/pool1/volumes/container/c1?project=p1");
    // In `default`, Incus lists a snapshot without the project.
    let fake = Fake::new(vec![ok(read_volume()), ok(json!([format!("{VOLUME}/snapshots/s1")])), ok(json!({"name": "s1", "created_at": "t"}))]);
    let mut order = volume_read_order(&fake);
    order["project"] = json!("default");
    let read = json!(volume_read(&order).expect("a read"));
    assert_eq!(read["snapshots"], json!([{"name": "s1", "created_at": "t"}]));
}

#[test]
fn volume_read_fails_an_answer_without_the_fields_read() {
    let mut cases: Vec<Vec<Reply>> = Vec::new();
    for (pointer, value) in [("/name", json!("other")), ("/type", json!("container")), ("/description", json!(null)), ("/config", json!(null)), ("/config/zfs.delegate", json!(true)), ("/used_by", json!("c1")), ("/used_by", json!([1]))] {
        let mut answer = read_volume();
        *answer.pointer_mut(pointer).expect("the field") = value;
        cases.push(vec![ok(answer), ok(json!([]))]);
    }
    cases.push(vec![ok(read_volume()), ok(json!(["/1.0/storage-pools/pool1/volumes/custom/other/snapshots/s1?project=p1"]))]);
    cases.push(vec![ok(read_volume()), ok(json!([format!("{VOLUME}/snapshots/..?project=p1")]))]);
    cases.push(vec![ok(read_volume()), ok(json!({"s1": 1}))]);
    cases.push(vec![ok(read_volume()), missing()]);
    cases.push(vec![ok(read_volume()), ok(json!([format!("{VOLUME}/snapshots/s1?project=p1")])), missing()]);
    cases.push(vec![ok(read_volume()), ok(json!([format!("{VOLUME}/snapshots/s1?project=p1")])), ok(json!({"name": "s2", "created_at": "t"}))]);
    cases.push(vec![ok(read_volume()), ok(json!([format!("{VOLUME}/snapshots/s1?project=p1")])), ok(json!({"name": "s1"}))]);
    cases.push(vec![Reply::Json(500, json!({"type": "error", "error_code": 500, "error": "boom"}))]);
    for (index, replies) in cases.into_iter().enumerate() {
        let fake = Fake::new(replies);
        assert_eq!(volume_read(&volume_read_order(&fake)).map_err(|failure| failure.code), Err("incus.api_failed"), "case {index}");
    }
}

#[test]
fn volume_read_refuses_its_input_before_any_request() {
    let fake = Fake::new(vec![]);
    for (field, value) in [("name", json!("a/b")), ("type", json!("custom/x")), ("type", json!("")), ("pool", json!("..")), ("project", json!(null)), ("timeout_ms", json!(0)), ("argv", json!(["zfs"]))] {
        let mut input = volume_read_order(&fake);
        input[field] = value.clone();
        assert_eq!(volume_read(&input).map_err(|failure| failure.code), Err("incus.input_invalid"), "{field} {value}");
    }
    let mut input = volume_read_order(&fake);
    input.as_object_mut().expect("an object").remove("type");
    assert_eq!(volume_read(&input).map_err(|failure| failure.code), Err("incus.input_invalid"), "type is required");
    assert!(fake.seen().is_empty());
}

#[test]
fn pool_read_takes_any_pool_name_incus_admits_and_encodes_it() {
    let long = "p".repeat(64);
    for (pool, path) in [("pool#1:a", "pool%231%3Aa".to_owned()), (long.as_str(), long.clone()), ("a%41", "a%2541".to_owned())] {
        let fake = Fake::new(vec![ok(json!({"name": pool, "driver": "zfs", "config": {}}))]);
        let mut input = pool_order(&fake);
        input["pool"] = json!(pool);
        assert_eq!(json!(pool_read(&input).expect("a read")), json!({"driver": "zfs", "config": {}}), "{pool}");
        assert_eq!(fake.seen()[0].path, format!("/1.0/storage-pools/{path}"), "{pool}");
    }
}

#[test]
fn volume_read_takes_any_name_incus_admits_and_encodes_it() {
    let fingerprint = "0b121a91976b4101a5dabf56cf8198d19fa119e617f235fec562f84e56b55155";
    let long = "v".repeat(64);
    for (project, pool, kind, name) in [
        ("p1", "pool1", "image", fingerprint),
        ("p#1", "pool:1", "custom", "inner#1:a"),
        (long.as_str(), long.as_str(), "virtual-machine", long.as_str()),
    ] {
        let raw = format!("/1.0/storage-pools/{pool}/volumes/{kind}/{name}");
        let encoded = format!("/1.0/storage-pools/{}/volumes/{kind}/{}", crate::read::encode(pool), crate::read::encode(name));
        let project_query = crate::read::encode(project);
        let fake = Fake::new(vec![
            ok(json!({"name": name, "type": kind, "description": "", "config": {}, "used_by": []})),
            // Incus lists the snapshot URL with the names as they are.
            ok(json!([format!("{raw}/snapshots/s1?project={project}")])),
            ok(json!({"name": "s1", "created_at": "t"})),
        ]);
        let order = json!({"socket": fake.socket(), "project": project, "pool": pool, "type": kind, "name": name, "timeout_ms": 2000});
        let read = json!(volume_read(&order).expect("a read"));
        assert_eq!(read["snapshots"], json!([{"name": "s1", "created_at": "t"}]), "{name}");
        assert_eq!(
            fake.seen().iter().map(|seen| seen.path.clone()).collect::<Vec<_>>(),
            [
                format!("{encoded}?project={project_query}"),
                format!("{encoded}/snapshots?project={project_query}"),
                format!("{encoded}/snapshots/s1?project={project_query}")
            ],
            "{name}"
        );
    }
    let fake = Fake::new(vec![]);
    for (field, value) in [("name", "a b"), ("project", "a\u{7}"), ("type", "bucket"), ("pool", "/")] {
        let mut order = volume_read_order(&fake);
        order[field] = json!(value);
        assert_eq!(volume_read(&order).map_err(|failure| failure.code), Err("incus.input_invalid"), "{field} {value}");
    }
    assert!(fake.seen().is_empty());
}

#[test]
fn volume_read_requires_used_by_and_reads_null_as_nothing() {
    let mut answer = read_volume();
    answer["used_by"] = Value::Null;
    let fake = Fake::new(vec![ok(answer), ok(json!([]))]);
    assert_eq!(json!(volume_read(&volume_read_order(&fake)).expect("a read"))["used_by"], json!([]));
    let mut answer = read_volume();
    answer.as_object_mut().expect("an object").remove("used_by");
    let fake = Fake::new(vec![ok(answer), ok(json!([]))]);
    assert_eq!(volume_read(&volume_read_order(&fake)).map_err(|failure| failure.code), Err("incus.api_failed"));
}

/// A spare recorded from the source `p2/pool1/v1/s1`, for an order whose source lives in project `p2`.
fn foreign_taking(fake: &Fake) -> Value {
    let mut input = taking(fake);
    input["source"]["project"] = json!("p2");
    input
}

/// The answers of `p2` that a take must never read: gone, or keeping its volumes in `default`.
fn origins() -> [Reply; 2] {
    [missing(), ok(json!({"name": "p2", "config": {"features.storage.volumes": "false"}}))]
}

fn origin_read(fake: &Fake) -> bool {
    fake.seen().iter().any(|seen| seen.path.starts_with("/1.0/projects/p2") || seen.path.contains("/custom/v1"))
}

#[test]
fn volume_take_needs_no_source_project_unless_it_copies() {
    let record = "p2/pool1/v1/s1";
    for origin in origins() {
        // An eligible spare: the rename and its read-back, then nothing of p2.
        let fake = Fake::new(vec![project("true"), missing(), ok(spare(record)), ok(json!({})), ok(stored_volume(record, json!([]))), origin]);
        assert_eq!(volume_ensure(&foreign_taking(&fake)), Ok(1));
        assert!(!origin_read(&fake), "an eligible spare reads no source project");
    }
    for origin in origins() {
        // A destination awaiting its key after a rename: the key is set, p2 unread.
        let mut grown = stored_volume(record, json!([]));
        grown["config"]["size"] = json!("2GiB");
        let fake = Fake::new(vec![project("true"), ok(stored_volume(record, json!([]))), ok(json!({})), ok(grown), origin]);
        let mut input = foreign_taking(&fake);
        input["config"] = json!({"size": "2GiB"});
        assert_eq!(volume_ensure(&input), Ok(1));
        assert!(!origin_read(&fake), "a destination awaiting its keys reads no source project");
    }
    for origin in origins() {
        // A converged repeat.
        let fake = Fake::new(vec![project("true"), ok(stored_volume(record, json!([]))), origin]);
        assert_eq!(volume_ensure(&foreign_taking(&fake)), Ok(0));
        assert!(!origin_read(&fake), "a repeat reads no source project");
    }
    // Only a copy reads p2, and refuses a gone or shared one before any write.
    for (origin, code) in origins().into_iter().zip(["incus.project_missing", "incus.project_storage_not_owned"]) {
        let fake = Fake::new(vec![project("true"), missing(), missing(), missing(), origin]);
        assert_eq!(codes(volume_ensure(&foreign_taking(&fake))), Err(code));
        assert_eq!(fake.seen()[4].path, "/1.0/projects/p2");
        assert!(writes(&fake).is_empty(), "a refusal writes nothing");
    }
    // Without take_from, the source's project is read first, as on main.
    let fake = Fake::new(vec![project("true"), missing()]);
    let mut input = foreign_taking(&fake);
    input.as_object_mut().expect("an object").remove("take_from");
    assert_eq!(codes(volume_ensure(&input)), Err("incus.project_missing"));
    assert_eq!(fake.seen()[1].path, "/1.0/projects/p2");
}

fn unavailable() -> Reply {
    Reply::Json(503, json!({"type": "error", "error_code": 503, "error": "unavailable"}))
}

#[test]
fn volume_take_after_a_dropped_or_refused_rename_reads_what_landed() {
    for failed in [Reply::Drop, unavailable()] {
        // The rename landed though its answer was lost: the destination holds the spare's provenance, and the key is set.
        let mut grown = stored_volume("p1/pool1/v1/s1", json!([]));
        grown["config"]["size"] = json!("2GiB");
        let fake = Fake::new(vec![
            project("true"), missing(), ok(spare("p1/pool1/v1/s1")), failed,
            ok(stored_volume("p1/pool1/v1/s1", json!([]))), ok(stored_volume("p1/pool1/v1/s1", json!([]))), ok(json!({})), ok(grown),
        ]);
        let mut input = taking(&fake);
        input["config"] = json!({"size": "2GiB"});
        assert_eq!(volume_ensure(&input), Ok(2), "the rename and the key");
        assert_eq!(writes(&fake), ["POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1", "PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1"]);
    }
}

#[test]
fn volume_take_renames_again_while_the_spare_still_qualifies_and_never_copies_it() {
    for failed in [Reply::Drop, unavailable()] {
        // The rename did not land and the spare is still there: it is renamed again, and the destination holds its content.
        let fake = Fake::new(vec![
            project("true"), missing(), ok(spare("p1/pool1/v1/s1")), failed, missing(), ok(spare("p1/pool1/v1/s1")),
            ok(json!({})), ok(stored_volume("p1/pool1/v1/s1", json!([]))),
        ]);
        assert_eq!(volume_ensure(&taking(&fake)), Ok(1));
        assert_eq!(writes(&fake), ["POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1"; 2], "two renames, no copy");
    }
    // A rename that keeps failing while the spare qualifies fails at the deadline, and the seed is never copied.
    let mut replies = vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1"))];
    for _ in 0..6 {
        replies.extend([unavailable(), missing(), ok(spare("p1/pool1/v1/s1"))]);
    }
    let fake = Fake::new(replies);
    let mut input = taking(&fake);
    input["timeout_ms"] = json!(1200);
    assert_eq!(codes(volume_ensure(&input)), Err("incus.api_failed"));
    let writes = writes(&fake);
    assert!(writes.len() >= 2 && writes.iter().all(|write| write == "POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1"), "only renames: {writes:?}");
    assert!(fake.seen().iter().all(|seen| !seen.path.contains("/custom/v1")), "the source is never read");
}

#[test]
fn volume_take_copies_after_a_failed_rename_only_when_the_spare_no_longer_qualifies() {
    let mut used = spare("p1/pool1/v1/s1");
    used["used_by"] = json!(["/1.0/instances/c1?project=p1"]);
    for after in [missing(), ok(used), ok(spare("p1/pool1/v1/s0"))] {
        let fake = Fake::new(then(vec![project("true"), missing(), ok(spare("p1/pool1/v1/s1")), unavailable(), missing(), after, missing(), parent(), snapshot(), missing()]));
        assert_eq!(volume_ensure(&taking(&fake)), Ok(1));
        assert_eq!(
            writes(&fake),
            [
                "POST /1.0/storage-pools/pool1/volumes/custom/spare-1?project=p1",
                "POST /1.0/storage-pools/pool1/volumes/custom?project=p1",
                "PUT /1.0/storage-pools/pool1/volumes/custom/v2?project=p1"
            ]
        );
    }
}

#[test]
fn root_growth_preserves_larger_or_incompatible_devices_and_requires_readback() {
    let root = |size| json!({"root": {"type": "disk", "pool": "pool1", "path": "/", "size": size}});
    let small = root("20GiB");
    let desired = root("32GiB");
    let large = root("48GiB");
    let order = |fake: &Fake| json!({
        "socket": fake.socket(), "project": "p1", "instance": "c1", "device": "root",
        "state": "present", "timeout_ms": 2000, "grow_only": true, "config": desired["root"],
    });
    let fake = Fake::new(vec![ok(instance(small)), queued(), finished(200), ok(instance(desired.clone()))]);
    assert_eq!(device_ensure(&order(&fake)), Ok(1));
    assert_eq!(fake.seen()[1].body["devices"], desired);
    assert_eq!(fake.seen()[1].if_match.as_deref(), Some("\"e1\""));

    let fake = Fake::new(vec![ok(instance(large))]);
    assert_eq!(device_ensure(&order(&fake)), Ok(0));
    assert_eq!(fake.seen().len(), 1);

    let mut other = root("20GiB");
    other["root"]["pool"] = json!("pool2");
    let fake = Fake::new(vec![ok(instance(other))]);
    assert_eq!(device_ensure(&order(&fake)).unwrap_err().code, "incus.not_converged");
    assert_eq!(fake.seen().len(), 1);
}
