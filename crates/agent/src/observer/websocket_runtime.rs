//! Reverb's boots and reports, which Orbit's Gateway took as `websocket:runtime:boot` and `websocket:runtime:report`.
//!
//! Orbit's Reverb (`orbit:reverb:start`) registers each process boot (`POST <registry>/processes/<id>/boots`) and
//! reports what it applied (`PUT <registry>/processes/<id>`). Here the registry endpoint is the node's Caddy, which
//! serves the snapshot the agent wrote, so the node takes these too: Caddy proxies them (after its bearer check) to
//! this listener on a Unix socket in the registry folder. The rules are Orbit's (`ReportWebSocketRuntimeAction`,
//! `RuntimeBootRequest`, `RuntimeReportRequest`), checked against the snapshot the node serves. Each accepted change
//! is kept in `<state>/websocket-runtime.json`, which `websocket.runtime_read` answers, and published on
//! `<prefix>.agent.<node>.websocket_runtime`.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::time::Duration;

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::executor::roles::{Settings, caddy, websocket};

/// The longest request body Reverb sends.
const BODY_MAX: usize = 4096;
/// How many earlier boots stay known, so an old one cannot come back.
const BOOTS_KEPT: usize = 32;

/// The runtime state the node keeps for its Reverb process.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Runtime {
    pub boot_id: Option<String>,
    #[serde(default)]
    pub boots: VecDeque<String>,
    pub epoch: Option<String>,
    pub applied_revision: Option<i64>,
    pub report_sequence: i64,
    pub state: Option<String>,
    pub error: Option<String>,
    pub app_count: Option<i64>,
    pub connections: Option<Value>,
    pub reported_at: Option<String>,
}

/// How fresh a report must be to confirm a revision (Orbit's `ReadWebSocketApplyStatusAction`).
pub const REPORT_FRESH_SECS: i64 = 15;

impl Runtime {
    /// Whether Reverb confirmed `revision` of registry `epoch` (Orbit's rule): its last report, within
    /// [`REPORT_FRESH_SECS`] of `now`, says it serves that epoch at that revision or a later one.
    pub fn confirms(&self, epoch: &str, revision: i64, now: chrono::DateTime<Utc>) -> bool {
        let fresh = self
            .reported_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| (now - at.with_timezone(&Utc)).num_seconds() < REPORT_FRESH_SECS);
        fresh
            && self.state.as_deref() == Some("serving")
            && self.epoch.as_deref() == Some(epoch)
            && self
                .applied_revision
                .is_some_and(|applied| applied >= revision)
    }
}

/// An answer to Reverb: the status and, for a refusal, Orbit's error code.
#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: u16,
    pub code: Option<&'static str>,
    /// Whether the runtime changed.
    pub changed: bool,
}

impl Reply {
    fn ok(changed: bool) -> Self {
        Self {
            status: 204,
            code: None,
            changed,
        }
    }

    fn refuse(status: u16, code: &'static str) -> Self {
        Self {
            status,
            code: Some(code),
            changed: false,
        }
    }
}

fn uuid(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|v| uuid::Uuid::parse_str(v).is_ok() && v.len() == 36)
}

/// `websocket:runtime:boot`: a new boot starts the runtime over; the same boot again changes nothing; an earlier boot
/// is superseded.
pub fn boot(runtime: &mut Runtime, body: &Value) -> Reply {
    let Some(boot_id) = uuid(&body["boot_id"]) else {
        return Reply::refuse(422, "validation.failed");
    };
    if runtime.boot_id.as_deref() == Some(boot_id) {
        return Reply::ok(false);
    }
    if runtime.boots.iter().any(|b| b == boot_id) {
        return Reply::refuse(409, "websocket.boot_superseded");
    }
    runtime.boots.push_back(boot_id.to_owned());
    while runtime.boots.len() > BOOTS_KEPT {
        runtime.boots.pop_front();
    }
    *runtime = Runtime {
        boot_id: Some(boot_id.to_owned()),
        boots: std::mem::take(&mut runtime.boots),
        state: Some("starting".into()),
        ..Runtime::default()
    };
    Reply::ok(true)
}

/// `websocket:runtime:report`: a report of the current boot, of the registry the node serves (`epoch`, at most its
/// `revision`), with a newer sequence and no lower revision than applied.
pub fn report(runtime: &mut Runtime, body: &Value, served: (&str, i64)) -> Reply {
    let int = |key: &str| body[key].as_i64().filter(|v| *v >= 1);
    let (Some(boot_id), Some(epoch), Some(revision), Some(sequence)) = (
        uuid(&body["boot_id"]),
        body["epoch"].as_str().filter(|e| !e.is_empty()),
        int("revision"),
        int("sequence"),
    ) else {
        return Reply::refuse(422, "validation.failed");
    };
    let state = match body["state"].as_str() {
        Some(state @ ("starting" | "serving")) => state,
        _ => return Reply::refuse(422, "validation.failed"),
    };
    let error = match &body["error"] {
        Value::Null => None,
        Value::String(e)
            if matches!(
                e.as_str(),
                "registry.unreachable" | "registry.apply_failed" | "registry.registration_failed"
            ) =>
        {
            Some(e.clone())
        }
        _ => return Reply::refuse(422, "validation.failed"),
    };
    if runtime.boot_id.as_deref() != Some(boot_id) || epoch != served.0 || revision > served.1 {
        return Reply::refuse(409, "websocket.report_conflict");
    }
    if sequence <= runtime.report_sequence {
        return Reply::ok(false);
    }
    if runtime
        .applied_revision
        .is_some_and(|applied| revision < applied)
    {
        return Reply::refuse(409, "websocket.report_regressed");
    }
    runtime.epoch = Some(epoch.to_owned());
    runtime.applied_revision = Some(revision);
    runtime.report_sequence = sequence;
    runtime.state = Some(state.to_owned());
    runtime.error = error;
    runtime.app_count = body["app_count"].as_i64();
    runtime.connections = Some(body["connections"].clone()).filter(|c| c.is_object());
    runtime.reported_at = Some(Utc::now().to_rfc3339());
    Reply::ok(true)
}

/// The Unix socket Caddy proxies Reverb's boots and reports to.
pub fn socket_path(s: &Settings) -> String {
    format!("{}/runtime.sock", websocket::registry_dir(s))
}

/// Where the runtime state is kept, root only.
pub fn state_path(s: &Settings) -> String {
    format!("{}/websocket-runtime.json", s.state)
}

/// The process id Reverb names in its paths (`REVERB_PROCESS_ID`).
fn process_id(s: &Settings) -> String {
    websocket::unit(s).trim_end_matches(".service").to_owned()
}

/// The epoch and revision of the snapshot the node serves.
fn served(s: &Settings) -> Option<(String, i64)> {
    let snapshot: Value =
        serde_json::from_slice(&std::fs::read(websocket::snapshot_path(s)).ok()?).ok()?;
    Some((
        snapshot["epoch"].as_str()?.to_owned(),
        snapshot["revision"].as_i64()?,
    ))
}

pub fn load(s: &Settings) -> Runtime {
    std::fs::read(state_path(s))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn store(s: &Settings, runtime: &Runtime) -> std::io::Result<()> {
    let path = state_path(s);
    let tmp = format!("{path}.new");
    std::fs::create_dir_all(&s.state)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(runtime).map_err(std::io::Error::other)?)?;
    std::fs::rename(tmp, path)
}

/// One request Caddy proxied: method, path and body.
fn parse(stream: &mut UnixStream) -> Option<(String, String, Vec<u8>)> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 8192 || stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8(head).ok()?;
    let mut lines = head.split("\r\n");
    let mut request = lines.next()?.split(' ');
    let (method, path) = (request.next()?.to_owned(), request.next()?.to_owned());
    let length = lines
        .filter_map(|l| l.split_once(':'))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if length > BODY_MAX {
        return None;
    }
    let mut body = vec![0u8; length];
    stream.read_exact(&mut body).ok()?;
    Some((method, path, body))
}

/// The path of a request target. A server must accept the absolute form (`http://host/path`, RFC 9112 section 3.2.2):
/// Caddy sends it when its environment names an HTTP proxy, even to a Unix socket upstream.
fn origin_path(target: &str) -> &str {
    match target
        .strip_prefix("http://")
        .or_else(|| target.strip_prefix("https://"))
    {
        Some(rest) => rest.find('/').map_or("/", |at| &rest[at..]),
        None => target,
    }
}

/// Answers one request and, when the runtime changed, keeps and publishes it.
fn handle(s: &Settings, runtime: &mut Runtime, method: &str, target: &str, body: &[u8]) -> Reply {
    let base = format!("/websocket-registry/processes/{}", process_id(s));
    let path = origin_path(target);
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return Reply::refuse(422, "validation.failed");
    };
    match (method, path.strip_prefix(&base)) {
        ("POST", Some("/boots")) => boot(runtime, &body),
        ("PUT", Some("")) => match served(s) {
            Some((epoch, revision)) => report(runtime, &body, (&epoch, revision)),
            None => Reply::refuse(409, "websocket.report_conflict"),
        },
        _ => Reply::refuse(404, "http.404"),
    }
}

fn respond(stream: &mut UnixStream, reply: &Reply) {
    let body = reply
        .code
        .map(|code| json!({"error": {"code": code}}).to_string())
        .unwrap_or_default();
    let reason = match reply.status {
        204 => "No Content",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Unprocessable Content",
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {} {reason}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        reply.status,
        body.len()
    );
}

/// Binds the socket for Caddy: root's, readable and writable by Caddy's group only.
fn bind(s: &Settings) -> Option<(UnixListener, u64)> {
    let path = socket_path(s);
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).ok()?;
    let gid = crate::executor::group_id(&caddy::server(s).group).ok()?;
    std::os::unix::fs::chown(&path, Some(0), Some(gid)).ok()?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o660)).ok()?;
    listener.set_nonblocking(true).ok()?;
    let inode = std::fs::metadata(&path).ok()?.ino();
    Some((listener, inode))
}

/// Serves Reverb's boots and reports while the websocket role is on the node; binds again when the role comes back.
pub fn serve(s: Settings, client: async_nats::Client, subject: String, rt: tokio::runtime::Handle) {
    let mut runtime = load(&s);
    let mut bound: Option<(UnixListener, u64)> = None;
    let mut idle = 0u32;
    loop {
        let path = socket_path(&s);
        let current = std::fs::metadata(&path).ok().map(|m| m.ino());
        if bound
            .as_ref()
            .is_some_and(|(_, inode)| current != Some(*inode))
        {
            bound = None;
        }
        let Some((listener, _)) = bound.as_ref() else {
            if Path::new(&websocket::registry_dir(&s)).is_dir() {
                bound = bind(&s);
            }
            std::thread::sleep(Duration::from_secs(5));
            continue;
        };
        match listener.accept() {
            Ok((mut stream, _)) => {
                idle = 0;
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let Some((method, path, body)) = parse(&mut stream) else {
                    continue;
                };
                let reply = handle(&s, &mut runtime, &method, &path, &body);
                if reply.changed {
                    if let Err(err) = store(&s, &runtime) {
                        tracing::warn!(%err, "websocket runtime state not kept");
                    }
                    let payload = serde_json::to_vec(&runtime).unwrap_or_default();
                    let (client, subject) = (client.clone(), subject.clone());
                    rt.spawn(async move {
                        if let Err(err) = client.publish(subject, payload.into()).await {
                            tracing::warn!(%err, "websocket runtime publish failed");
                        }
                    });
                }
                respond(&mut stream, &reply);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                idle = idle.saturating_add(1);
                std::thread::sleep(Duration::from_millis(if idle > 50 { 500 } else { 50 }));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(500)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOOT: &str = "0b6d2f9e-6a52-4f5e-9d3c-1f2a3b4c5d6e";
    const OTHER: &str = "7c1e2d3f-4a5b-4c6d-8e9f-0a1b2c3d4e5f";

    fn report_body(sequence: i64, revision: i64) -> Value {
        json!({"boot_id": BOOT, "sequence": sequence, "epoch": "e1", "revision": revision, "state": "serving",
            "app_count": 2, "connections": {"a": 1}, "error": null})
    }

    #[test]
    fn a_boot_starts_the_runtime_and_an_earlier_one_is_superseded() {
        let mut r = Runtime::default();
        assert_eq!(boot(&mut r, &json!({"boot_id": "nope"})).status, 422);
        assert_eq!(boot(&mut r, &json!({"boot_id": BOOT})), Reply::ok(true));
        assert_eq!(r.state.as_deref(), Some("starting"));
        assert_eq!(boot(&mut r, &json!({"boot_id": BOOT})), Reply::ok(false));
        assert_eq!(boot(&mut r, &json!({"boot_id": OTHER})), Reply::ok(true));
        assert_eq!(
            boot(&mut r, &json!({"boot_id": BOOT})).code,
            Some("websocket.boot_superseded")
        );
    }

    #[test]
    fn only_a_fresh_serving_report_of_the_revision_confirms_it() {
        let mut r = Runtime::default();
        let now = Utc::now();
        assert!(!r.confirms("e1", 3, now));
        boot(&mut r, &json!({"boot_id": BOOT}));
        assert_eq!(
            report(&mut r, &report_body(1, 3), ("e1", 3)),
            Reply::ok(true)
        );
        assert!(r.confirms("e1", 3, now));
        assert!(r.confirms("e1", 2, now));
        assert!(
            !r.confirms("e1", 4, now),
            "a later revision is not confirmed yet"
        );
        assert!(!r.confirms("e2", 3, now), "another epoch is not confirmed");
        let later = Utc::now() + chrono::TimeDelta::seconds(REPORT_FRESH_SECS);
        assert!(
            !r.confirms("e1", 3, later),
            "a stale report confirms nothing"
        );
        r.state = Some("starting".into());
        assert!(!r.confirms("e1", 3, now));
    }

    #[test]
    fn reports_follow_orbits_rules() {
        let mut r = Runtime::default();
        boot(&mut r, &json!({"boot_id": BOOT}));
        assert_eq!(
            report(&mut r, &report_body(1, 3), ("e1", 3)),
            Reply::ok(true)
        );
        assert_eq!(r.applied_revision, Some(3));
        assert_eq!(r.state.as_deref(), Some("serving"));
        assert_eq!(r.app_count, Some(2));
        // An old sequence is a repeat.
        assert_eq!(
            report(&mut r, &report_body(1, 3), ("e1", 3)),
            Reply::ok(false)
        );
        // A revision the node does not serve, another epoch or another boot conflicts.
        assert_eq!(
            report(&mut r, &report_body(2, 4), ("e1", 3)).code,
            Some("websocket.report_conflict")
        );
        assert_eq!(
            report(&mut r, &report_body(2, 3), ("e2", 3)).code,
            Some("websocket.report_conflict")
        );
        let mut other = report_body(2, 3);
        other["boot_id"] = json!(OTHER);
        assert_eq!(
            report(&mut r, &other, ("e1", 3)).code,
            Some("websocket.report_conflict")
        );
        // An applied revision never goes back.
        assert_eq!(
            report(&mut r, &report_body(2, 2), ("e1", 3)).code,
            Some("websocket.report_regressed")
        );
        let mut bad = report_body(3, 3);
        bad["state"] = json!("down");
        assert_eq!(report(&mut r, &bad, ("e1", 3)).status, 422);
        let mut bad = report_body(3, 3);
        bad["error"] = json!("anything");
        assert_eq!(report(&mut r, &bad, ("e1", 3)).status, 422);
    }

    fn settings() -> Settings {
        let mut s = crate::executor::roles::tests::settings("orbit-omega");
        s.state = std::env::temp_dir()
            .join(format!("orbit-runtime-{}", uuid::Uuid::new_v4()))
            .to_string_lossy()
            .into_owned();
        s
    }

    #[test]
    fn a_request_in_absolute_form_is_routed_by_its_path() {
        let s = settings();
        let mut r = Runtime::default();
        let boot_body = json!({"boot_id": BOOT}).to_string();
        let reply = handle(
            &s,
            &mut r,
            "POST",
            "http://127.0.0.1:8791/websocket-registry/processes/orbit-omega-websocket/boots",
            boot_body.as_bytes(),
        );
        assert_eq!(reply, Reply::ok(true));
        assert_eq!(origin_path("https://h"), "/");
        assert_eq!(origin_path("/a"), "/a");
    }

    #[test]
    fn requests_are_routed_by_the_process_path() {
        let s = settings();
        let mut r = Runtime::default();
        let boot_body = json!({"boot_id": BOOT}).to_string();
        let reply = handle(
            &s,
            &mut r,
            "POST",
            "/websocket-registry/processes/orbit-omega-websocket/boots",
            boot_body.as_bytes(),
        );
        assert_eq!(reply, Reply::ok(true));
        let reply = handle(
            &s,
            &mut r,
            "POST",
            "/websocket-registry/processes/other/boots",
            boot_body.as_bytes(),
        );
        assert_eq!(reply.status, 404);
        assert_eq!(
            handle(
                &s,
                &mut r,
                "PUT",
                "/websocket-registry/processes/orbit-omega-websocket",
                b"{"
            )
            .status,
            422
        );
    }

    #[test]
    fn the_state_survives_an_agent_restart() {
        let s = settings();
        let mut r = Runtime::default();
        boot(&mut r, &json!({"boot_id": BOOT}));
        store(&s, &r).unwrap();
        assert_eq!(load(&s), r);
        let _ = std::fs::remove_dir_all(&s.state);
    }
}
