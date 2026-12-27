//! `incus.instance.read` against a fake Incus that answers its REST API on a unix socket in a scratch folder.

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use super::{instance_read, Disk, InstanceRead, Origin, Snapshot};

const INSTANCE: &str = "/1.0/instances/copy-1?project=throwaway";
const SNAPSHOTS: &str = "/1.0/instances/copy-1/snapshots?project=throwaway";
const READY: &str = "/internal/ready";

struct Fake {
    _dir: tempfile::TempDir,
    socket: String,
    /// Every request target the fake received, with its size of answer.
    requests: Arc<Mutex<Vec<(String, usize)>>>,
    /// How long the fake waits before each answer.
    pause: Arc<Mutex<std::time::Duration>>,
    /// How many answers the fake has written.
    answered: Arc<std::sync::atomic::AtomicUsize>,
    /// The raw answers to `GET /internal/ready`.
    ready: Arc<Mutex<Ready>>,
}

/// The raw HTTP answers the fake gives `GET /internal/ready`: each of `first` once, then `then` for good.
struct Ready {
    first: std::collections::VecDeque<String>,
    then: String,
}

/// One raw HTTP answer with `body`.
fn reply(code: u16, body: &str) -> String {
    format!(
        "HTTP/1.0 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// Incus's answer while it starts, and once it is ready.
fn not_ready() -> String {
    reply(503, &error(503).1.to_string())
}

fn is_ready() -> String {
    reply(200, &sync(&Value::Null).1.to_string())
}

fn sync(metadata: &Value) -> (u16, Value) {
    (
        200,
        json!({"type": "sync", "status": "Success", "status_code": 200, "metadata": metadata}),
    )
}

fn error(code: u16) -> (u16, Value) {
    (
        code,
        json!({"type": "error", "error": "no", "error_code": code}),
    )
}

/// A snapshot name as one percent-encoded path part, every byte but the unreserved ones escaped.
fn encoded(name: &str) -> String {
    name.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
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
        let pause = Arc::new(Mutex::new(std::time::Duration::ZERO));
        let wait = Arc::clone(&pause);
        let ready = Arc::new(Mutex::new(Ready {
            first: std::collections::VecDeque::new(),
            then: is_ready(),
        }));
        let script = Arc::clone(&ready);
        let answered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let written = Arc::clone(&answered);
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
                assert!(
                    line.starts_with("GET ") && line.ends_with(" HTTP/1.0"),
                    "a read only: {line}"
                );
                let target = line.split(' ').nth(1).expect("a target").to_owned();
                let reply = if target == READY {
                    let mut script = script.lock().expect("ready");
                    script
                        .first
                        .pop_front()
                        .unwrap_or_else(|| script.then.clone())
                } else {
                    let (code, envelope) =
                        routes.get(&target).cloned().unwrap_or_else(|| error(404));
                    reply(code, &envelope.to_string())
                };
                seen.lock().expect("requests").push((target, reply.len()));
                let delay = *wait.lock().expect("pause");
                std::thread::sleep(delay);
                let _ = stream.write_all(reply.as_bytes());
                written.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        Self {
            _dir: dir,
            socket: socket.display().to_string(),
            requests,
            ready,
            pause,
            answered,
        }
    }

    /// A fake that holds `copy-1` with `metadata` and the snapshots `(name, created_at, config)`.
    fn instance(metadata: &Value, snapshots: &[(&str, &str, Value)]) -> Self {
        let mut routes = BTreeMap::new();
        routes.insert(INSTANCE.to_owned(), sync(metadata));
        // Incus lists each snapshot with its project and its name not escaped; the read asks for it encoded twice, since Incus
        // unescapes it twice.
        let urls: Vec<String> = snapshots
            .iter()
            .map(|(name, ..)| format!("/1.0/instances/copy-1/snapshots/{name}?project=throwaway"))
            .collect();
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
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .map(|(target, _)| target.clone())
            .collect()
    }

    fn largest_answer(&self) -> usize {
        self.requests
            .lock()
            .expect("requests")
            .iter()
            .map(|(_, size)| *size)
            .max()
            .unwrap_or(0)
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
        &[
            ("base", "2026-11-28T10:00:00Z", json!({})),
            ("after", "2026-11-28T11:00:00Z", json!({})),
        ],
    );
    let read = incus_fixture!(instance_read, &fake.order()).expect("a read");
    let InstanceRead::Present {
        status,
        config,
        snapshots,
        expanded,
        devices: None,
        ipv4_addresses: None,
        last_used_at: None,
    } = read
    else {
        panic!("present: {read:?}")
    };
    assert_eq!(expanded, None, "no expanded fields without the option");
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
fn answers_the_last_start_time_only_on_request() {
    let started = "2026-12-03T02:00:00.001Z";
    let fake = Fake::instance(
        &json!({
            "name": "copy-1", "status": "Running", "config": {}, "last_used_at": started,
        }),
        &[],
    );
    let mut order = fake.order();
    order["last_used_at"] = json!(true);
    let read = incus_fixture!(instance_read, &order).expect("a start time read");
    let InstanceRead::Present { last_used_at, .. } = read else {
        panic!("present: {read:?}")
    };
    assert_eq!(last_used_at.as_deref(), Some(started));
}

#[test]
fn a_long_snapshot_history_with_large_configs_reads_one_snapshot_at_a_time() {
    // 18 snapshots of 300 KB of configuration each, twice with the expanded one: 10.8 MB together, more than the 4 MB one
    // answer may carry.
    let history = json!({"user.user-data": "x".repeat(300 * 1024)});
    let names: Vec<String> = (0..18).map(|index| format!("snap-{index}")).collect();
    let snapshots: Vec<(&str, &str, Value)> = names
        .iter()
        .map(|name| (name.as_str(), "2026-11-28T10:00:00Z", history.clone()))
        .collect();
    let fake = Fake::instance(
        &json!({"name": "copy-1", "status": "Running", "config": {"volatile.uuid": "u"}}),
        &snapshots,
    );
    // The deadline is not what this test checks: 20 answers of 600 KB in a debug build on a loaded Node may take longer than
    // the usual 5 s.
    let mut order = fake.order();
    order["timeout_seconds"] = json!(600);
    let read = incus_fixture!(instance_read, &order).expect("a read");
    let InstanceRead::Present { snapshots, .. } = read else {
        panic!("present: {read:?}")
    };
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot.name.as_str())
            .collect::<Vec<_>>(),
        names
    );
    assert!(
        fake.largest_answer() < 1024 * 1024,
        "one answer holds one snapshot: {} bytes",
        fake.largest_answer()
    );
    assert!(fake
        .targets()
        .iter()
        .all(|target| !target.contains("recursion")));
}

#[test]
fn reads_any_snapshot_name_incus_admits() {
    let long = "a1".repeat(32);
    let fake = Fake::instance(
        &json!({"name": "copy-1", "status": "Stopped", "config": {}}),
        &[
            ("2026-11-28T13:00:00Z", "2026-11-28T13:00:00Z", json!({})),
            (long.as_str(), "2026-11-28T13:01:00Z", json!({})),
        ],
    );
    let read = incus_fixture!(instance_read, &fake.order()).expect("a read");
    let InstanceRead::Present { snapshots, .. } = read else {
        panic!("present: {read:?}")
    };
    assert_eq!(
        snapshots
            .iter()
            .map(|snapshot| snapshot.name.as_str())
            .collect::<Vec<_>>(),
        ["2026-11-28T13:00:00Z", long.as_str()]
    );
    assert!(
        fake.targets().contains(
            &"/1.0/instances/copy-1/snapshots/2026-11-28T13%253A00%253A00Z?project=throwaway"
                .to_owned()
        ),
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
    let read = incus_fixture!(instance_read, &fake.order()).expect("a read");
    let InstanceRead::Present { snapshots, .. } = read else {
        panic!("present: {read:?}")
    };
    assert_eq!(
        snapshots,
        [
            ("seedA", "2026-11-28T10:00:00Z"),
            ("seed%41", "2026-11-28T11:00:00Z"),
            ("build%1", "2026-11-28T12:00:00Z"),
            ("a\u{7f}b", "2026-11-28T13:00:00Z")
        ]
        .map(|(name, created_at)| Snapshot {
            name: name.to_owned(),
            created_at: created_at.to_owned()
        })
    );
    for target in [
        "/1.0/instances/copy-1/snapshots/seedA?project=throwaway",
        "/1.0/instances/copy-1/snapshots/seed%252541?project=throwaway",
        "/1.0/instances/copy-1/snapshots/build%25251?project=throwaway",
        "/1.0/instances/copy-1/snapshots/a%257Fb?project=throwaway",
    ] {
        assert!(
            fake.targets().contains(&target.to_owned()),
            "{target} in {:?}",
            fake.targets()
        );
    }
}

#[test]
fn refuses_a_snapshot_answer_for_another_name() {
    let fake = Fake::new(BTreeMap::from([
        (
            INSTANCE.to_owned(),
            sync(&json!({"name": "copy-1", "status": "Stopped", "config": {}})),
        ),
        (
            SNAPSHOTS.to_owned(),
            sync(&json!([
                "/1.0/instances/copy-1/snapshots/seed%41?project=throwaway"
            ])),
        ),
        (
            "/1.0/instances/copy-1/snapshots/seed%252541?project=throwaway".to_owned(),
            sync(&json!({"name": "seedA", "created_at": "2026-11-28T10:00:00Z"})),
        ),
    ]));
    assert_eq!(
        incus_fixture!(instance_read, &fake.order()).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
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
        let fake = Fake::new(BTreeMap::from([
            (INSTANCE.to_owned(), present.clone()),
            (SNAPSHOTS.to_owned(), sync(&json!([url]))),
        ]));
        assert_eq!(
            incus_fixture!(instance_read, &fake.order()).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{url}"
        );
        assert_eq!(fake.targets(), [INSTANCE, SNAPSHOTS], "no read of {url}");
    }
}

#[test]
fn serializes_as_the_receipt_output() {
    let fake = Fake::new(BTreeMap::from([
        (
            INSTANCE.to_owned(),
            sync(&json!({"name": "copy-1", "status": "Running", "config": {"volatile.uuid": "u"}})),
        ),
        (SNAPSHOTS.to_owned(), sync(&json!([]))),
    ]));
    let read = incus_fixture!(instance_read, &fake.order()).expect("a read");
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
fn presence_checks_the_named_instance_without_reading_snapshots() {
    let present = json!({"name": "copy-1", "status": "Running", "config": {}});
    for (reply, expected) in [
        (sync(&present), Ok(true)),
        (error(404), Ok(false)),
        (error(500), Err("incus.api_failed")),
        (
            sync(&json!({"name": "other", "status": "Running", "config": {}})),
            Err("incus.api_failed"),
        ),
        (
            sync(&json!({"name": "copy-1", "config": {}})),
            Err("incus.api_failed"),
        ),
    ] {
        let fake = Fake::new(BTreeMap::from([(INSTANCE.to_owned(), reply)]));
        let query: super::InstanceQuery = serde_json::from_value(fake.order()).unwrap();
        assert_eq!(query.exists().map_err(|e| e.code), expected);
        assert_eq!(fake.targets(), [INSTANCE]);
    }
}

#[test]
fn a_missing_instance_reads_absent() {
    let fake = Fake::new(BTreeMap::new());
    assert_eq!(
        incus_fixture!(instance_read, &fake.order()),
        Ok(InstanceRead::Absent)
    );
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
        BTreeMap::from([
            (INSTANCE.to_owned(), present.clone()),
            (SNAPSHOTS.to_owned(), error(500)),
        ]),
        BTreeMap::from([
            (INSTANCE.to_owned(), present.clone()),
            (SNAPSHOTS.to_owned(), error(404)),
        ]),
        BTreeMap::from([
            (INSTANCE.to_owned(), present),
            (
                SNAPSHOTS.to_owned(),
                sync(&json!([
                    "/1.0/instances/copy-1/snapshots/base?project=throwaway"
                ])),
            ),
            (base, error(404)),
        ]),
    ] {
        let fake = Fake::new(routes.clone());
        assert_eq!(
            incus_fixture!(instance_read, &fake.order()).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{routes:?}"
        );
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
    .map(|metadata| {
        BTreeMap::from([
            (INSTANCE.to_owned(), sync(metadata)),
            (SNAPSHOTS.to_owned(), sync(&json!([]))),
        ])
    })
    .collect();
    for urls in [
        json!(["/1.0/instances/copy-1/snapshots/a/b?project=throwaway"]),
        json!({}),
    ] {
        cases.push(BTreeMap::from([
            (INSTANCE.to_owned(), present.clone()),
            (SNAPSHOTS.to_owned(), sync(&urls)),
        ]));
    }
    cases.push(BTreeMap::from([
        (INSTANCE.to_owned(), present),
        (
            SNAPSHOTS.to_owned(),
            sync(&json!([
                "/1.0/instances/copy-1/snapshots/base?project=throwaway"
            ])),
        ),
        (
            "/1.0/instances/copy-1/snapshots/base?project=throwaway".to_owned(),
            sync(&json!({"name": "base"})),
        ),
    ]));
    for routes in cases {
        let fake = Fake::new(routes.clone());
        assert_eq!(
            incus_fixture!(instance_read, &fake.order()).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{routes:?}"
        );
    }
}

#[test]
fn an_unreachable_socket_fails() {
    let order = json!({"socket": "/nonexistent/incus.socket", "project": "throwaway", "name": "copy-1", "timeout_seconds": 1});
    assert_eq!(
        incus_fixture!(instance_read, &order).map_err(|failure| failure.code),
        Err("incus.api_failed")
    );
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
        assert_eq!(
            incus_fixture!(instance_read, &order).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{order}"
        );
    }
    assert!(
        fake.targets().is_empty(),
        "no request before the input is valid"
    );
}

/// A container with its own root override, an attached custom volume, and a profile's disk and NIC, as Incus answers it.
fn expandable() -> Value {
    json!({
        "name": "copy-1",
        "type": "container",
        "status": "Running",
        "ephemeral": false,
        "config": {"volatile.uuid": "u"},
        "devices": {"root": {"type": "disk", "path": "/", "pool": "orbit-instances"}, "inner-pool": {"type": "disk", "pool": "orbit-instances", "source": "inner-12", "path": "/var/lib/inner"}},
        "expanded_devices": {
            "root": {"type": "disk", "path": "/", "pool": "orbit-instances"},
            "shared": {"type": "disk", "source": "/srv/shared", "path": "/mnt/shared"},
            "inner-pool": {"type": "disk", "pool": "orbit-instances", "source": "inner-12", "path": "/var/lib/inner"},
            "eth0": {"type": "nic", "network": "orbitinst0"}
        },
    })
}

fn routes(metadata: &Value) -> BTreeMap<String, (u16, Value)> {
    BTreeMap::from([
        (INSTANCE.to_owned(), sync(metadata)),
        (SNAPSHOTS.to_owned(), sync(&json!([]))),
    ])
}

#[test]
fn expanded_answers_the_type_ephemeral_and_every_expanded_disk_with_its_origin() {
    let fake = Fake::new(routes(&expandable()));
    let mut order = fake.order();
    order["expanded"] = json!(true);
    let read = incus_fixture!(instance_read, &order).expect("a read");
    assert_eq!(
        serde_json::to_value(&read).expect("JSON"),
        json!({
            "state": "present",
            "status": "Running",
            "config": {"volatile.uuid": "u"},
            "snapshots": [],
            "type": "container",
            "ephemeral": false,
            "disks": [
                {"key": "inner-pool", "pool": "orbit-instances", "source": "inner-12", "path": "/var/lib/inner", "origin": "instance"},
                {"key": "root", "pool": "orbit-instances", "source": null, "path": "/", "origin": "instance"},
                {"key": "shared", "pool": null, "source": "/srv/shared", "path": "/mnt/shared", "origin": "profile"}
            ]
        })
    );
    let InstanceRead::Present {
        expanded: Some(expanded),
        ..
    } = read
    else {
        panic!("expanded: {read:?}")
    };
    // Sorted by key, whatever order the map keeps: the same with and without serde_json's preserve_order.
    assert_eq!(
        expanded
            .disks
            .iter()
            .map(|disk| disk.key.as_str())
            .collect::<Vec<_>>(),
        ["inner-pool", "root", "shared"]
    );
    assert_eq!(
        expanded.disks[2],
        Disk {
            key: "shared".to_owned(),
            pool: None,
            source: Some("/srv/shared".to_owned()),
            path: Some("/mnt/shared".to_owned()),
            origin: Origin::Profile
        }
    );
    assert_eq!(fake.targets(), [INSTANCE, SNAPSHOTS], "no further request");
}

#[test]
fn expanded_answers_an_ephemeral_virtual_machine_and_one_without_disks() {
    let mut metadata = expandable();
    metadata["type"] = json!("virtual-machine");
    metadata["ephemeral"] = json!(true);
    metadata["devices"] = json!({});
    metadata["expanded_devices"] = json!({"eth0": {"type": "nic"}});
    let fake = Fake::new(routes(&metadata));
    let mut order = fake.order();
    order["expanded"] = json!(true);
    let read =
        serde_json::to_value(incus_fixture!(instance_read, &order).expect("a read")).expect("JSON");
    assert_eq!(
        (&read["type"], &read["ephemeral"], &read["disks"]),
        (&json!("virtual-machine"), &json!(true), &json!([]))
    );
}

#[test]
fn without_expanded_the_answer_is_byte_identical() {
    let fake = Fake::new(routes(&expandable()));
    let plain =
        r#"{"state":"present","status":"Running","config":{"volatile.uuid":"u"},"snapshots":[]}"#;
    assert_eq!(
        serde_json::to_string(&incus_fixture!(instance_read, &fake.order()).expect("a read"))
            .expect("JSON"),
        plain
    );
    let mut off = fake.order();
    off["expanded"] = json!(false);
    assert_eq!(
        serde_json::to_string(&incus_fixture!(instance_read, &off).expect("a read")).expect("JSON"),
        plain
    );
    // And a plain read needs none of the expanded fields.
    let fake = Fake::new(routes(
        &json!({"name": "copy-1", "status": "Running", "config": {"volatile.uuid": "u"}}),
    ));
    assert_eq!(
        serde_json::to_string(&incus_fixture!(instance_read, &fake.order()).expect("a read"))
            .expect("JSON"),
        plain
    );
}

#[test]
fn expanded_fails_an_answer_without_the_fields_it_reads() {
    let mut cases = Vec::new();
    for field in ["type", "ephemeral", "devices", "expanded_devices"] {
        let mut metadata = expandable();
        metadata.as_object_mut().expect("an object").remove(field);
        cases.push(metadata);
    }
    for (pointer, value) in [
        ("/ephemeral", json!("no")),
        ("/type", json!(1)),
        ("/expanded_devices/root/pool", json!(7)),
        ("/expanded_devices/root/type", json!(null)),
    ] {
        let mut metadata = expandable();
        *metadata.pointer_mut(pointer).expect("the field") = value;
        cases.push(metadata);
    }
    for metadata in cases {
        let fake = Fake::new(routes(&metadata));
        let mut order = fake.order();
        order["expanded"] = json!(true);
        assert_eq!(
            incus_fixture!(instance_read, &order).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{metadata}"
        );
    }
}

#[test]
fn expanded_takes_only_a_boolean() {
    let fake = Fake::new(BTreeMap::new());
    for value in [json!("true"), json!(1), json!(null), json!({})] {
        let mut order = fake.order();
        order["expanded"] = value;
        assert_eq!(
            incus_fixture!(instance_read, &order).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{order}"
        );
    }
    assert!(
        fake.targets().is_empty(),
        "no request before the input is valid"
    );
}

/// A fake that holds `copy-1` running with one snapshot, and answers `GET /internal/ready` 503 `unready` times, then 200;
/// `usize::MAX` is never ready.
fn ready_fake(unready: usize) -> Fake {
    let fake = Fake::instance(
        &json!({"name": "copy-1", "status": "Running", "config": {"volatile.uuid": "0b8f"}}),
        &[("base", "2026-11-28T10:00:00Z", json!({}))],
    );
    let mut script = fake.ready.lock().expect("ready");
    if unready == usize::MAX {
        script.then = not_ready();
    } else {
        script.first = std::iter::repeat_n(not_ready(), unready).collect();
    }
    drop(script);
    fake
}

const READ_TARGETS: [&str; 3] = [
    INSTANCE,
    SNAPSHOTS,
    "/1.0/instances/copy-1/snapshots/base?project=throwaway",
];

fn with(order: &Value, extra: &Value) -> Value {
    let mut order = order.clone();
    for (key, value) in extra.as_object().expect("an object") {
        order[key] = value.clone();
    }
    order
}

fn read_value(order: &Value) -> Value {
    serde_json::to_value(incus_fixture!(instance_read, order).expect("a read")).expect("JSON")
}

#[test]
fn without_ready_or_socket_root_the_requests_and_the_answer_are_as_before() {
    let expected = json!({
        "state": "present",
        "status": "Running",
        "config": {"volatile.uuid": "0b8f"},
        "snapshots": [{"name": "base", "created_at": "2026-11-28T10:00:00Z"}],
    });
    for extra in [json!({}), json!({"ready": false})] {
        // The fake is never ready, so only a read that sends no ready request succeeds.
        let fake = ready_fake(usize::MAX);
        assert_eq!(
            read_value(&with(&fake.order(), &extra)),
            expected,
            "{extra}"
        );
        assert_eq!(fake.targets(), READ_TARGETS, "no ready request: {extra}");
    }
}

#[test]
fn ready_asks_again_every_500_ms_until_incus_is_ready_then_reads() {
    let fake = ready_fake(2);
    let plain = read_value(&fake.order());
    let fake = ready_fake(2);
    let started = std::time::Instant::now();
    let read = read_value(&with(&fake.order(), &json!({"ready": true})));
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(1000),
        "two pauses of 500 ms"
    );
    assert_eq!(read, plain, "the answer is the plain read's");
    let mut expected = vec![READY, READY, READY];
    expected.extend(READ_TARGETS);
    assert_eq!(fake.targets(), expected);
}

#[test]
fn ready_reads_an_instance_incus_does_not_hold_as_absent() {
    let fake = Fake::new(BTreeMap::new());
    assert_eq!(
        read_value(&with(&fake.order(), &json!({"ready": true}))),
        json!({"state": "absent"})
    );
    assert_eq!(fake.targets(), [READY, INSTANCE]);
}

#[test]
fn ready_retries_a_socket_that_is_not_there_yet() {
    let fake = ready_fake(0);
    // The socket appears only after a second, as when the inner Incus starts: a renamed socket keeps its listener.
    let later = format!("{}.later", fake.socket);
    std::fs::rename(&fake.socket, &later).expect("the socket moved away");
    let (from, to) = (later, fake.socket.clone());
    let back = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(1200));
        std::fs::rename(from, to).expect("the socket back");
    });
    assert_eq!(
        incus_fixture!(instance_read, &fake.order())
            .expect_err("no socket yet")
            .code,
        "incus.api_failed",
        "without ready a missing socket fails"
    );
    let read = read_value(&with(&fake.order(), &json!({"ready": true})));
    back.join().expect("the rename");
    assert_eq!(read["status"], json!("Running"));
    let mut expected = vec![READY];
    expected.extend(READ_TARGETS);
    assert_eq!(
        fake.targets(),
        expected,
        "nothing reached the fake before its socket was there"
    );
}

#[test]
fn ready_fails_operation_timeout_when_incus_is_still_not_ready_at_the_deadline() {
    let fake = ready_fake(usize::MAX);
    let started = std::time::Instant::now();
    let failure = incus_fixture!(
        instance_read,
        &with(&fake.order(), &json!({"ready": true, "timeout_seconds": 1}),)
    )
    .expect_err("never ready");
    assert_eq!(failure.code, "incus.operation_timeout");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "bounded by timeout_seconds"
    );
    let targets = fake.targets();
    assert!(
        (2..=3).contains(&targets.len()) && targets.iter().all(|target| target == READY),
        "one request every 500 ms, no read: {targets:?}"
    );
}

#[test]
fn ready_takes_only_a_boolean() {
    let fake = ready_fake(0);
    for ready in [json!("yes"), json!(1), json!(null)] {
        assert_eq!(
            incus_fixture!(
                instance_read,
                &with(&fake.order(), &json!({"ready": ready}))
            )
            .expect_err("refused")
            .code,
            "incus.input_invalid",
            "{ready}"
        );
    }
    assert!(fake.targets().is_empty(), "a refused input sends nothing");
}

/// Moves the fake's socket to `<root>/var/lib/incus/unix.socket`, Incus's own layout inside an instance's root.
fn into_root(fake: &Fake) -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("a root");
    std::fs::create_dir_all(root.path().join("var/lib/incus")).expect("the folders");
    std::fs::rename(&fake.socket, root.path().join("var/lib/incus/unix.socket"))
        .expect("the socket moved");
    root
}

fn in_root(fake: &Fake, root: &std::path::Path) -> Value {
    with(
        &fake.order(),
        &json!({"socket_root": root.display().to_string(), "socket": "/var/lib/incus/unix.socket"}),
    )
}

#[test]
fn socket_root_resolves_the_socket_inside_the_root_and_reads_as_before() {
    let fake = ready_fake(0);
    let plain = read_value(&fake.order());
    let root = into_root(&fake);
    assert_eq!(read_value(&in_root(&fake, root.path())), plain);
    let both = with(&in_root(&fake, root.path()), &json!({"ready": true}));
    assert_eq!(read_value(&both), plain);
    let mut expected: Vec<&str> = READ_TARGETS.to_vec();
    expected.extend(READ_TARGETS);
    expected.push(READY);
    expected.extend(READ_TARGETS);
    assert_eq!(fake.targets(), expected);
}

#[test]
fn a_link_in_the_root_that_points_out_of_it_resolves_inside_it() {
    // The fake sits outside the root, at `<outside>/var/lib/incus/unix.socket`.
    let fake = ready_fake(0);
    let outside = into_root(&fake);
    let outer = outside.path().join("var/lib/incus");
    let relative = format!(
        "{}{}",
        "../".repeat(16),
        outer.display().to_string().trim_start_matches('/')
    );
    for target in [outer.display().to_string(), relative] {
        let root = tempfile::tempdir().expect("a root");
        std::fs::create_dir_all(root.path().join("var/lib")).expect("the folders");
        std::os::unix::fs::symlink(&target, root.path().join("var/lib/incus")).expect("the link");
        // A plain Node path follows the link out of the root and reaches the fake.
        let plain = with(
            &fake.order(),
            &json!({"socket": root.path().join("var/lib/incus/unix.socket").display().to_string()}),
        );
        assert_eq!(read_value(&plain)["status"], json!("Running"), "{target}");
        let before = fake.targets().len();
        assert_eq!(
            incus_fixture!(instance_read, &in_root(&fake, root.path()))
                .expect_err("refused")
                .code,
            "incus.api_failed",
            "{target}"
        );
        assert_eq!(
            incus_fixture!(
                instance_read,
                &with(
                    &in_root(&fake, root.path()),
                    &json!({"ready": true, "timeout_seconds": 1})
                )
            )
            .expect_err("refused")
            .code,
            "incus.operation_timeout",
            "{target}"
        );
        assert_eq!(
            fake.targets().len(),
            before,
            "nothing reached the socket outside the root: {target}"
        );
    }
}

#[test]
fn an_absolute_link_in_the_root_is_taken_from_the_root() {
    let fake = ready_fake(0);
    let root = into_root(&fake);
    std::fs::rename(root.path().join("var/lib/incus"), root.path().join("real"))
        .expect("the folder moved");
    std::os::unix::fs::symlink("/real", root.path().join("var/lib/incus")).expect("the link");
    assert_eq!(
        read_value(&in_root(&fake, root.path()))["status"],
        json!("Running")
    );
}

#[test]
fn a_dot_dot_link_in_the_root_resolves_while_other_renames_run() {
    // The kernel answers `EAGAIN` to a `..` resolved inside a root while any rename runs on the Node; that is no timeout.
    let fake = ready_fake(0);
    let root = into_root(&fake);
    std::fs::rename(root.path().join("var/lib/incus"), root.path().join("real"))
        .expect("the folder moved");
    std::os::unix::fs::symlink("../../real", root.path().join("var/lib/incus")).expect("the link");
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let churn = {
        let stop = Arc::clone(&stop);
        let scratch = tempfile::tempdir().expect("a scratch folder");
        std::thread::spawn(move || {
            let (a, b) = (scratch.path().join("a"), scratch.path().join("b"));
            std::fs::write(&a, "").expect("a file");
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                std::fs::rename(&a, &b).expect("a rename");
                std::fs::rename(&b, &a).expect("a rename");
            }
        })
    };
    let reads: Vec<_> = (0..200)
        .map(|_| {
            incus_fixture!(instance_read, &in_root(&fake, root.path()))
                .map_err(|failure| (failure.code, failure.detail))
        })
        .collect();
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    churn.join().expect("the renames");
    for read in reads {
        assert!(matches!(read, Ok(InstanceRead::Present { .. })), "{read:?}");
    }
}

#[test]
fn socket_root_refuses_a_proc_magic_link() {
    // `/proc/self/root` is a magic link to the Node's own root: through it the socket would leave any root.
    let fake = ready_fake(0);
    let magic = format!("/self/root{}", fake.socket);
    let plain = with(&fake.order(), &json!({"socket": format!("/proc{magic}")}));
    assert_eq!(
        read_value(&plain)["status"],
        json!("Running"),
        "a plain path follows the magic link"
    );
    let before = fake.targets().len();
    let order = with(
        &fake.order(),
        &json!({"socket_root": "/proc", "socket": magic}),
    );
    assert_eq!(
        incus_fixture!(instance_read, &order)
            .expect_err("refused")
            .code,
        "incus.api_failed"
    );
    assert_eq!(fake.targets().len(), before, "nothing reached the socket");
}

#[test]
fn socket_root_refuses_a_path_that_is_not_plain_or_not_a_folder() {
    let fake = ready_fake(0);
    let scratch = tempfile::tempdir().expect("a scratch folder");
    let file = scratch.path().join("file");
    std::fs::write(&file, "").expect("a file");
    let invalid = [
        json!({"socket_root": "relative/root"}),
        json!({"socket_root": ""}),
        json!({"socket_root": "/a/../b"}),
        json!({"socket_root": "/a/.."}),
        json!({"socket_root": "/a\u{0}b"}),
        json!({"socket_root": 7}),
        json!({"socket_root": null}),
        json!({"socket_root": ["/a"]}),
        json!({"socket_root": {"path": "/a"}}),
        json!({"socket_root": true}),
        json!({"socket_root": "/a", "socket": null}),
        json!({"socket_root": "/a", "socket": 7}),
        json!({"socket_root": "/a", "socket": "/var/lib/./incus/unix.socket"}),
        json!({"socket_root": "/a", "socket": "relative.socket"}),
        json!({"socket_root": "/a", "socket": "/x\u{0}"}),
    ];
    for case in invalid {
        assert_eq!(
            incus_fixture!(instance_read, &with(&fake.order(), &case))
                .expect_err("refused")
                .code,
            "incus.input_invalid",
            "{case}"
        );
    }
    for root in [scratch.path().join("missing"), file] {
        let case = json!({"socket_root": root.display().to_string(), "ready": true});
        assert_eq!(
            incus_fixture!(instance_read, &with(&fake.order(), &case))
                .expect_err("refused")
                .code,
            "incus.api_failed",
            "{case}"
        );
    }
    assert!(fake.targets().is_empty(), "a refused input sends nothing");
}

#[test]
fn ready_takes_only_http_200_and_never_parses_the_body() {
    // A 202 with a sync envelope is not ready; it is asked again.
    let fake = ready_fake(0);
    fake.ready.lock().expect("ready").first =
        [reply(202, &sync(&Value::Null).1.to_string())].into();
    let plain = read_value(&ready_fake(0).order());
    assert_eq!(
        read_value(&with(&fake.order(), &json!({"ready": true}))),
        plain
    );
    let mut expected = vec![READY, READY];
    expected.extend(READ_TARGETS);
    assert_eq!(fake.targets(), expected);
    // A 202 for good is never ready.
    let fake = ready_fake(0);
    fake.ready.lock().expect("ready").then = reply(202, &sync(&Value::Null).1.to_string());
    let failure = incus_fixture!(
        instance_read,
        &with(&fake.order(), &json!({"ready": true, "timeout_seconds": 1}),)
    )
    .expect_err("never 200");
    assert_eq!(failure.code, "incus.operation_timeout");
    assert!(fake.targets().iter().all(|target| target == READY));
    // A 200 with an empty body, no envelope at all, is ready.
    let fake = ready_fake(0);
    fake.ready.lock().expect("ready").then = "HTTP/1.0 200 OK\r\n\r\n".to_owned();
    assert_eq!(
        read_value(&with(&fake.order(), &json!({"ready": true}))),
        plain
    );
    let mut expected = vec![READY];
    expected.extend(READ_TARGETS);
    assert_eq!(fake.targets(), expected);
}

#[test]
fn socket_root_takes_any_absolute_spelling_of_a_folder() {
    let fake = ready_fake(0);
    let plain = read_value(&fake.order());
    let root = into_root(&fake);
    let path = root.path().display().to_string();
    let doubled = path.replace('/', "//");
    for spelling in [
        format!("{path}/"),
        format!("{path}//"),
        format!("{path}/."),
        format!("{path}/./"),
        doubled,
        format!("/./{}", &path[1..]),
    ] {
        let order = with(
            &fake.order(),
            &json!({"socket_root": spelling, "socket": "/var/lib/incus/unix.socket"}),
        );
        assert_eq!(read_value(&order), plain, "{spelling}");
    }
    // `/` is a root too: the socket is then the Node path, without magic links.
    let socket = format!("{path}/var/lib/incus/unix.socket");
    assert_eq!(
        read_value(&with(
            &fake.order(),
            &json!({"socket_root": "/", "socket": socket})
        )),
        plain
    );
}

#[test]
fn socket_root_without_socket_takes_the_default_socket_inside_the_root() {
    let fake = ready_fake(0);
    let plain = read_value(&fake.order());
    let root = into_root(&fake);
    let mut order = with(
        &fake.order(),
        &json!({"socket_root": root.path().display().to_string(), "ready": true}),
    );
    order.as_object_mut().expect("an object").remove("socket");
    assert_eq!(read_value(&order), plain);
    let mut expected: Vec<&str> = READ_TARGETS.to_vec();
    expected.push(READY);
    expected.extend(READ_TARGETS);
    assert_eq!(fake.targets(), expected);
}

#[test]
fn a_null_socket_without_socket_root_is_still_the_default_socket() {
    // Main took `"socket": null` as the default socket; only a root makes it a refusal.
    // Nothing connects: the order passes its socket check and stops at a budget of 0.
    let order =
        json!({"socket": null, "project": "throwaway", "name": "copy-1", "timeout_seconds": 0});
    let failure = incus_fixture!(instance_read, &order).expect_err("the budget refuses");
    assert_eq!(
        (failure.code, failure.detail.as_str()),
        ("incus.input_invalid", "timeout_seconds")
    );
}

/// A copy as real ones are: profile keys under its own, a NIC with a legacy egress filter, a proxy, a unix-char and a disk.
fn devised() -> Value {
    let mut metadata = expandable();
    metadata["expanded_config"] = json!({"volatile.uuid": "u", "security.nesting": "true", "limits.memory": "4GiB", "raw.idmap": "both 1000 1000"});
    metadata["expanded_devices"] = json!({
        "root": {"type": "disk", "path": "/", "pool": "pool-a", "size": "20GiB"},
        "eth0": {"type": "nic", "network": "net0", "name": "eth0", "security.acls": "net0-egress", "ipv4.address": "10.1.2.3"},
        "web": {"type": "proxy", "listen": "tcp:0.0.0.0:8080", "connect": "tcp:127.0.0.1:80"},
        "kvm": {"type": "unix-char", "source": "/dev/kvm"},
    });
    metadata
}

#[test]
fn devices_answers_the_expanded_config_and_every_expanded_device_of_any_type() {
    let fake = Fake::new(routes(&devised()));
    let mut order = fake.order();
    order["devices"] = json!(true);
    let read = incus_fixture!(instance_read, &order).expect("a read");
    assert_eq!(
        serde_json::to_value(&read).expect("JSON"),
        json!({
            "state": "present",
            "status": "Running",
            "config": {"volatile.uuid": "u"},
            "snapshots": [],
            "expanded_config": {"limits.memory": "4GiB", "raw.idmap": "both 1000 1000", "security.nesting": "true", "volatile.uuid": "u"},
            "expanded_devices": {
                "eth0": {"ipv4.address": "10.1.2.3", "name": "eth0", "network": "net0", "security.acls": "net0-egress", "type": "nic"},
                "kvm": {"source": "/dev/kvm", "type": "unix-char"},
                "root": {"path": "/", "pool": "pool-a", "size": "20GiB", "type": "disk"},
                "web": {"connect": "tcp:127.0.0.1:80", "listen": "tcp:0.0.0.0:8080", "type": "proxy"},
            },
        })
    );
    assert_eq!(fake.targets(), [INSTANCE, SNAPSHOTS], "no further request");
    // Sorted by key whatever order the JSON map keeps, so the answer is the same with and without preserve_order.
    let text = serde_json::to_string(&read).expect("JSON");
    assert!(
        text.find("\"eth0\"") < text.find("\"kvm\"")
            && text.find("\"kvm\"") < text.find("\"root\""),
        "{text}"
    );
    // With `expanded` too, both sets of fields come.
    order["expanded"] = json!(true);
    let both =
        serde_json::to_value(incus_fixture!(instance_read, &order).expect("a read")).expect("JSON");
    assert!(
        both.get("disks").is_some() && both.get("expanded_devices").is_some(),
        "{both}"
    );
}

#[test]
fn without_devices_the_answer_is_byte_identical() {
    let fake = Fake::new(routes(&devised()));
    let plain =
        r#"{"state":"present","status":"Running","config":{"volatile.uuid":"u"},"snapshots":[]}"#;
    assert_eq!(
        serde_json::to_string(&incus_fixture!(instance_read, &fake.order()).expect("a read"))
            .expect("JSON"),
        plain
    );
    let mut off = fake.order();
    off["devices"] = json!(false);
    assert_eq!(
        serde_json::to_string(&incus_fixture!(instance_read, &off).expect("a read")).expect("JSON"),
        plain
    );
    assert_eq!(fake.targets(), [INSTANCE, SNAPSHOTS, INSTANCE, SNAPSHOTS]);
}

#[test]
fn devices_fails_an_answer_without_string_maps() {
    let mut cases = Vec::new();
    for field in ["expanded_config", "expanded_devices"] {
        let mut metadata = devised();
        metadata.as_object_mut().expect("an object").remove(field);
        cases.push(metadata);
    }
    for (pointer, value) in [
        ("/expanded_config/limits.memory", json!(4)),
        ("/expanded_devices/eth0/name", json!(null)),
        ("/expanded_devices/kvm", json!("unix-char")),
        ("/expanded_config", json!([])),
    ] {
        let mut metadata = devised();
        *metadata.pointer_mut(pointer).expect("the field") = value;
        cases.push(metadata);
    }
    for metadata in cases {
        let fake = Fake::new(routes(&metadata));
        let mut order = fake.order();
        order["devices"] = json!(true);
        assert_eq!(
            incus_fixture!(instance_read, &order).map_err(|failure| failure.code),
            Err("incus.api_failed"),
            "{metadata}"
        );
    }
}

#[test]
fn devices_takes_only_a_boolean() {
    let fake = Fake::new(BTreeMap::new());
    for value in [json!("true"), json!(1), json!(null), json!({})] {
        let mut order = fake.order();
        order["devices"] = value;
        assert_eq!(
            incus_fixture!(instance_read, &order).map_err(|failure| failure.code),
            Err("incus.input_invalid"),
            "{order}"
        );
    }
    assert!(
        fake.targets().is_empty(),
        "no request before the input is valid"
    );
}

#[test]
fn devices_reads_within_one_deadline_of_at_most_60_seconds() {
    assert_eq!(crate::read::devices_budget(600), 60);
    assert_eq!(crate::read::devices_budget(30), 30);
    // Each answer comes within the 2 s deadline, but two answers together outlast it: one deadline spans the read. A slow
    // Node only makes the read reach its deadline sooner.
    let fake = Fake::instance(&devised(), &[("s1", "2026-11-30T09:00:00Z", json!({}))]);
    *fake.pause.lock().expect("pause") = std::time::Duration::from_millis(1_500);
    let mut order = fake.order();
    order["timeout_seconds"] = json!(2);
    order["devices"] = json!(true);
    let failure = incus_fixture!(instance_read, &order).expect_err("a timeout");
    assert_eq!(
        failure.code, "incus.operation_timeout",
        "{}",
        failure.detail
    );
    // The read ends at the deadline and does not wait for the answer it asked for: the fake writes a second answer 1.5 s
    // after its request, at least 1 s after the deadline. On a Node slow enough that the first answer itself comes only at
    // the deadline, the read ends on that first request.
    let answered = fake.answered.load(std::sync::atomic::Ordering::SeqCst);
    let targets = fake.targets();
    assert!(
        answered < targets.len() || targets.len() == 1,
        "the read ended before the fake answered its last request: {answered} answers to {targets:?}; {}",
        failure.detail
    );
}

#[test]
fn instance_read_names_only_global_ipv4_addresses_on_the_requested_interface() {
    let mut replies = routes(&expandable());
    let state = INSTANCE.replace("?project=", "/state?project=");
    replies.insert(
        state.clone(),
        sync(&json!({"network":{
            "eth0":{"addresses":[
                {"family":"inet","scope":"global","address":"10.253.6.10"},
                {"family":"inet","scope":"local","address":"127.0.0.1"},
                {"family":"inet6","scope":"global","address":"fd00::10"}
            ]},
            "eth1":{"addresses":[{"family":"inet","scope":"global","address":"10.253.7.10"}]}
        }})),
    );
    let fake = Fake::new(replies);
    let mut order = fake.order();
    order["ipv4_interface"] = json!("eth0");
    let read =
        serde_json::to_value(incus_fixture!(instance_read, &order).expect("a read")).unwrap();
    assert_eq!(read["ipv4_addresses"], json!(["10.253.6.10"]));
    assert_eq!(fake.targets(), [INSTANCE, &state, SNAPSHOTS]);
}

#[test]
fn root_disk_usage_reads_state_root_bytes_without_listing_snapshots() {
    let state = INSTANCE.replace("?project=", "/state?project=");
    let replies = BTreeMap::from([(
        state.clone(),
        sync(&json!({"disk": {"root": {"usage": 472_928_256_u64, "total": 42_949_672_960_u64}}})),
    )]);
    let fake = Fake::new(replies);
    let usage = crate::root_disk_usage(Some(&fake.socket), "throwaway", "copy-1", 30)
        .expect("root disk usage");
    assert_eq!(usage, Some(472_928_256));
    assert_eq!(fake.targets(), [state]);
}
