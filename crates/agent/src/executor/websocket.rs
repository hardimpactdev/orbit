//! `websocket.registry_apply`: Reverb serves the registry the Gateway sent. With an app `check`, Reverb must serve (or
//! drop) that app; without one (`websocket:sync`, a role add or converge), Reverb must report the snapshot's revision
//! (Orbit's runtime report, [`crate::observer::websocket_runtime::Runtime::confirms`]).
//! `websocket.app_rotate`: the same, for a registry that holds an app's new secret: Reverb accepts the new secret and
//! refuses the previous one (Orbit's `websocket:app:rotate`; the Gateway issues the secret and advances the revision).
//! `websocket.runtime_read`: the boot and report Reverb last gave the node (`observer::websocket_runtime`).
//!
//! The agent writes the snapshot where the node's Caddy serves it as Reverb's registry
//! endpoint, sends Reverb Orbit's revision hint (`/internal/orbit/registry-changed`) so it pulls
//! at once, and checks the change over Pusher's HTTP API: a signed request for the app answers
//! 200 once Reverb serves it; when dropping an app (`present: false`), Reverb must both report
//! serving the snapshot's epoch at that revision or later
//! ([`crate::observer::websocket_runtime::Runtime::confirms`]) and answer 404 to the signed
//! request. A snapshot of the same epoch with a lower revision than the node holds is refused
//! (`websocket.registry_superseded`), so a late resend never rolls the registry back.
//!
//! `websocket.registry_apply` also keeps Reverb's listener for Instances (Orbit's `reverb.orbit:8443`): a Caddy site for
//! the Gateway's host name on [`access::INSTANCE_REVERB_PORT`], bound to the node's private address and, when the node
//! has it, the Instance bridge's address, with a certificate from Caddy's local authority. The container ACL guards it
//! ([`access`]). The answer carries the addresses and that authority's root certificate, which attached Instances trust.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use orbit_host::{FileLock, FileMode, NodeSystem, file_publish, lock_exclusive};
use serde_json::{Value, json};
use sha2::Sha256;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use super::{Context, roles::access, roles::caddy, roles::instances, roles::websocket, route};

/// How long the agent waits for Reverb to serve the change; below the Gateway's action timeout.
const APPLY_WAIT: Duration = Duration::from_secs(25);

fn check_snapshot(snapshot: &Value) -> Result<(), String> {
    let ok = snapshot["schema_version"] == 1
        && snapshot["epoch"].as_str().is_some_and(|e| !e.is_empty())
        && snapshot["revision"].as_i64().is_some_and(|r| r >= 1)
        && snapshot["apps"].is_array();
    if ok {
        Ok(())
    } else {
        Err("params.snapshot is not a registry snapshot".into())
    }
}

/// Pusher's signed query for `GET path` (auth_version 1.0, HMAC-SHA256 of method, path and
/// sorted query).
pub fn signed_query(method: &str, path: &str, key: &str, secret: &str, timestamp: u64) -> String {
    let query = format!("auth_key={key}&auth_timestamp={timestamp}&auth_version=1.0");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(format!("{method}\n{path}\n{query}").as_bytes());
    let signature: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{query}&auth_signature={signature}")
}

/// One plain HTTP/1.1 request to 127.0.0.1; returns the status code.
fn http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> std::io::Result<u16> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    stream.write_all(req.as_bytes())?;
    let mut head = [0u8; 12];
    stream.read_exact(&mut head)?;
    std::str::from_utf8(&head[9..12])
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::other("invalid HTTP status line"))
}

/// The token Reverb accepts revision hints with, from its env file.
fn notification_token(path: &str) -> Result<String, String> {
    let env = fs::read_to_string(path).map_err(|e| format!("read {path}: {e}"))?;
    env.lines()
        .find_map(|l| l.strip_prefix("REVERB_NOTIFICATION_TOKEN="))
        .map(str::to_string)
        .ok_or_else(|| format!("{path} holds no REVERB_NOTIFICATION_TOKEN"))
}

pub fn group_id(name: &str) -> Result<u32, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: getgrnam reads a NUL-terminated name; the gid is copied out at once.
    let gr = unsafe { libc::getgrnam(c.as_ptr()) };
    if gr.is_null() {
        return Err(format!("no group {name}"));
    }
    Ok(unsafe { (*gr).gr_gid })
}

/// How long an apply waits for another apply on the node: that one's Reverb check, with room, below the Gateway's
/// action timeout.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// The registry lock: one apply at a time on the node, from the check of the held revision through Reverb's check of the
/// published one. The agent runs several orders at once and the Gateway does not order registry Operations, so without
/// it an older revision could pass the check before a newer one is written and then overwrite it.
fn registry_lock(path: &str) -> Result<FileLock, String> {
    lock_exclusive(&NodeSystem::new(), &format!("{path}.lock"), LOCK_WAIT)
        .map_err(|e| format!("websocket.registry_busy: {e}"))
}

/// Takes the registry lock, refuses a snapshot the node's own supersedes, and publishes the snapshot whole. Answers the
/// lock, which the caller holds until Reverb serves the change.
fn publish_registry(path: &str, snapshot: &Value, mode: FileMode) -> Result<FileLock, String> {
    let lock = registry_lock(path)?;
    refuse_superseded(path, snapshot)?;
    let body = serde_json::to_vec(snapshot).map_err(|e| e.to_string())?;
    file_publish(Path::new(path), &body, mode).map_err(|e| format!("publish {path}: {e}"))?;
    Ok(lock)
}

/// One app's credentials for the signed check.
struct Check<'a> {
    app_id: &'a str,
    key: &'a str,
    secret: &'a str,
}

fn credential<'a>(check: &'a Value, k: &str) -> Result<&'a str, String> {
    check[k]
        .as_str()
        .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric()))
        .ok_or_else(|| format!("params.check.{k} is required"))
}

fn check_param(check: &Value) -> Result<Check<'_>, String> {
    Ok(Check {
        app_id: credential(check, "app_id")?,
        key: credential(check, "key")?,
        secret: credential(check, "secret")?,
    })
}

/// Pusher's channel list for the app, signed with `secret`: Reverb answers 200 while it serves the app with that
/// secret.
fn signed_status(port: u16, check: &Check, secret: &str) -> std::io::Result<u16> {
    let path = format!("/apps/{}/channels", check.app_id);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let query = signed_query("GET", &path, check.key, secret, now);
    http(port, "GET", &format!("{path}?{query}"), &[], "")
}

/// Why `incoming` must not replace `current`: the same epoch at a lower revision.
fn superseded(current: &Value, incoming: &Value) -> Option<String> {
    let (held, sent) = (
        current["revision"].as_i64()?,
        incoming["revision"].as_i64()?,
    );
    (current["epoch"] == incoming["epoch"] && held > sent).then(|| {
        format!("websocket.registry_superseded: the node holds revision {held}, newer than {sent}")
    })
}

/// Refuses `snapshot` when the snapshot the node holds at `path` supersedes it.
fn refuse_superseded(path: &str, snapshot: &Value) -> Result<(), String> {
    let held = fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    match held.and_then(|current| superseded(&current, snapshot)) {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// Hints Reverb and polls `done` until it returns `None` or `wait` elapses.
fn poll_applied(
    port: u16,
    bearer: &str,
    hint: &str,
    wait: Duration,
    poll: Duration,
    mut done: impl FnMut() -> Option<String>,
) -> Result<(), String> {
    let deadline = Instant::now() + wait;
    loop {
        // Reverb may be restarting (a new epoch restarts it); keep hinting until it serves.
        let _ = http(
            port,
            "POST",
            "/internal/orbit/registry-changed",
            &[
                ("Authorization", bearer),
                ("Content-Type", "application/json"),
            ],
            hint,
        );
        let last = match done() {
            None => return Ok(()),
            Some(missing) => missing,
        };
        if Instant::now() >= deadline {
            return Err(format!("{last} within {}s", wait.as_secs()));
        }
        std::thread::sleep(poll);
    }
}

/// Writes the snapshot, hints Reverb, and waits until `done` holds for Reverb's answers; `done`
/// answers what is still missing, or `None`. The registry lock is held throughout, so another
/// apply neither writes nor checks between this one's write and its check.
fn apply(
    ctx: &Context,
    snapshot: &Value,
    done: impl FnMut() -> Option<String>,
) -> Result<(), String> {
    let s = &ctx.roles;
    check_snapshot(snapshot)?;
    let path = websocket::snapshot_path(s);
    // Root's, readable by the Caddy group, which serves it as Reverb's registry endpoint.
    let mode = FileMode {
        owner: Some((0, group_id(&caddy::server(s).group)?)),
        mode: 0o640,
    };
    let _lock = publish_registry(&path, snapshot, mode)?;

    let token = notification_token(&websocket::notification_env(s))?;
    let bearer = format!("Bearer {token}");
    let hint = json!({"epoch": snapshot["epoch"], "revision": snapshot["revision"]}).to_string();
    poll_applied(
        s.websocket_port,
        &bearer,
        &hint,
        APPLY_WAIT,
        Duration::from_millis(500),
        done,
    )
}

fn answer(result: std::io::Result<u16>) -> Result<u16, String> {
    result.map_err(|e| format!("Reverb is unreachable: {e}"))
}

/// Reverb's listener for Instances: its host name and the node's private address.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Listener {
    hostname: String,
    address: Ipv4Addr,
}

/// The listener's Caddy site: `hostname` on the Instance port at `binds`, to Reverb on `upstream`.
/// Ported from Orbit's `WebSocketCaddySiteRenderer`: `/internal/*` answers 403 because the agent
/// reaches `/internal/orbit/registry-changed` directly on `127.0.0.1`.
pub fn listener_site(hostname: &str, binds: &[Ipv4Addr], upstream: u16) -> String {
    let binds = binds
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "# Managed by Orbit. websocket.registry_apply rewrites this file. Reverb's listener for Instances.\n\
         https://{hostname}:{port} {{\n\
         \tbind {binds}\n\
         \ttls internal\n\
         \thandle /internal/* {{\n\
         \t\trespond 403\n\
         \t}}\n\
         \thandle {{\n\
         \t\treverse_proxy 127.0.0.1:{upstream}\n\
         \t}}\n\
         }}\n",
        port = access::INSTANCE_REVERB_PORT,
    )
}

/// Publishes the listener site and answers its addresses and the root certificate attached Instances trust.
fn converge_listener(ctx: &Context, listener: &Listener) -> Result<Value, String> {
    let s = &ctx.roles;
    if !access::valid_hostname(&listener.hostname) {
        return Err("params.listener.hostname is not a host name".into());
    }
    if !listener.address.is_private() {
        return Err("params.listener.address must be a private IPv4 address".into());
    }
    let bridge = access::bridge_gateway(s)?;
    if let Some(gateway) = bridge {
        let name = instances::bridge(s);
        instances::admit(
            &name,
            vec![websocket::ufw_rule(s, &gateway.to_string())],
            "ufw",
        )?;
    }
    let mut binds = vec![listener.address];
    binds.extend(bridge.filter(|b| *b != listener.address));
    let desired = BTreeMap::from([(
        websocket::LISTENER_FILE.to_owned(),
        listener_site(&listener.hostname, &binds, s.websocket_port),
    )]);
    let published = {
        let lock = route::lock(s)?;
        route::publish(s, websocket::LISTENER_FILE, &desired, &lock)?
    };
    // Caddy makes its local authority when it first serves a `tls internal` site.
    let root = caddy::server(s).authority_root()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let certificate = loop {
        match fs::read_to_string(&root) {
            Ok(pem) if pem.starts_with("-----BEGIN CERTIFICATE-----") => break pem,
            _ if Instant::now() >= deadline => {
                return Err(format!(
                    "Caddy made no local authority at {root} within 15s"
                ));
            }
            _ => std::thread::sleep(Duration::from_millis(250)),
        }
    };
    Ok(json!({
        "hostname": listener.hostname, "port": access::INSTANCE_REVERB_PORT,
        "addresses": binds.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "bridge_address": bridge.map(|b| b.to_string()),
        "certificate": certificate, "changed": published["reloaded"],
    }))
}

/// Why Reverb has not reported `epoch` at `revision` or later.
fn revision_pending(
    runtime: &crate::observer::websocket_runtime::Runtime,
    revision: i64,
) -> String {
    format!(
        "Reverb did not report revision {revision} (last report: {} at revision {})",
        runtime.state.as_deref().unwrap_or("none"),
        runtime.applied_revision.unwrap_or_default()
    )
}

/// Checks one poll of `websocket.registry_apply` for an app check (`present: true` or
/// `present: false`).
///
/// For `present: true`, Reverb must answer `200` to the signed Pusher request.
/// For `present: false`, Reverb must both report serving `epoch` at `revision` or later
/// ([`crate::observer::websocket_runtime::Runtime::confirms`]) and answer `404` to the signed
/// request: a `404` from an older revision or any other status (`401`, `403`, `500`, `503`) is
/// not a confirmation.
fn check_app_confirmed(
    present: bool,
    app_id: &str,
    epoch: &str,
    revision: i64,
    runtime: &crate::observer::websocket_runtime::Runtime,
    now: chrono::DateTime<chrono::Utc>,
    status: impl FnOnce() -> Result<u16, String>,
) -> Result<u16, String> {
    if present {
        return match status() {
            Ok(200) => Ok(200),
            Ok(code) => Err(format!(
                "Reverb did not serve app {app_id} (Reverb answered {code})"
            )),
            Err(e) => Err(format!("Reverb did not serve app {app_id} ({e})")),
        };
    }
    if !runtime.confirms(epoch, revision, now) {
        return Err(format!(
            "Reverb did not drop app {app_id}: {}",
            revision_pending(runtime, revision)
        ));
    }
    match status() {
        Ok(404) => Ok(404),
        Ok(code) => Err(format!(
            "Reverb did not drop app {app_id} (Reverb answered {code}, expected 404)"
        )),
        Err(e) => Err(format!("Reverb did not drop app {app_id} ({e})")),
    }
}

pub fn registry_apply(ctx: &Context, params: &Value) -> Result<Value, String> {
    let snapshot = &params["snapshot"];
    let check_value = &params["check"];
    let listener: Listener = serde_json::from_value(params["listener"].clone())
        .map_err(|e| format!("params.listener: {e}"))?;
    if check_value.is_null() {
        return confirm_revision(ctx, snapshot, &listener);
    }
    check_snapshot(snapshot)?;
    let epoch = snapshot["epoch"].as_str().unwrap_or_default();
    let revision = snapshot["revision"].as_i64().unwrap_or_default();
    let check = check_param(check_value)?;
    let present = check_value["present"]
        .as_bool()
        .ok_or("params.check.present must be a boolean")?;
    let port = ctx.roles.websocket_port;
    let mut status = 0;
    apply(ctx, snapshot, || {
        let runtime = crate::observer::websocket_runtime::load(&ctx.roles);
        match check_app_confirmed(
            present,
            check.app_id,
            epoch,
            revision,
            &runtime,
            chrono::Utc::now(),
            || answer(signed_status(port, &check, check.secret)),
        ) {
            Ok(code) => {
                status = code;
                None
            }
            Err(missing) => Some(missing),
        }
    })?;
    let listener = converge_listener(ctx, &listener)?;
    Ok(json!({
        "epoch": snapshot["epoch"],
        "revision": snapshot["revision"],
        "app_id": check.app_id,
        "served": present,
        "status": status,
        "listener": listener,
    }))
}

/// The registry without an app check: done once Reverb reports the snapshot's epoch at its revision or later.
fn confirm_revision(ctx: &Context, snapshot: &Value, listener: &Listener) -> Result<Value, String> {
    check_snapshot(snapshot)?;
    let epoch = snapshot["epoch"].as_str().unwrap_or_default();
    let revision = snapshot["revision"].as_i64().unwrap_or_default();
    apply(ctx, snapshot, || {
        let runtime = crate::observer::websocket_runtime::load(&ctx.roles);
        (!runtime.confirms(epoch, revision, chrono::Utc::now()))
            .then(|| revision_pending(&runtime, revision))
    })?;
    let listener = converge_listener(ctx, listener)?;
    Ok(json!({
        "epoch": snapshot["epoch"],
        "revision": snapshot["revision"],
        "confirmed": true,
        "listener": listener,
    }))
}

/// Whether the snapshot lists the app with the check's key and secret.
fn holds_secret(snapshot: &Value, check: &Check) -> bool {
    snapshot["apps"].as_array().is_some_and(|apps| {
        apps.iter().any(|app| {
            app["app_id"].as_str() == Some(check.app_id)
                && app["key"].as_str() == Some(check.key)
                && app["secret"].as_str() == Some(check.secret)
        })
    })
}

/// `websocket.app_rotate`: the snapshot holds the app's new secret. Reverb must answer a request signed with the new
/// secret and refuse one signed with the previous secret.
pub fn app_rotate(ctx: &Context, params: &Value) -> Result<Value, String> {
    let snapshot = &params["snapshot"];
    let check_value = &params["check"];
    let check = check_param(check_value)?;
    let previous = credential(check_value, "previous_secret")?;
    if previous == check.secret {
        return Err("params.check.previous_secret must differ from the new secret".into());
    }
    if !holds_secret(snapshot, &check) {
        return Err(format!(
            "params.snapshot does not hold app {} with the new secret",
            check.app_id
        ));
    }
    let port = ctx.roles.websocket_port;
    let mut statuses = (0, 0);
    apply(ctx, snapshot, || {
        let new = match answer(signed_status(port, &check, check.secret)) {
            Ok(code) => code,
            Err(e) => {
                return Some(format!(
                    "Reverb did not take the new secret of app {} ({e})",
                    check.app_id
                ));
            }
        };
        let old = match answer(signed_status(port, &check, previous)) {
            Ok(code) => code,
            Err(e) => {
                return Some(format!(
                    "Reverb did not take the new secret of app {} ({e})",
                    check.app_id
                ));
            }
        };
        statuses = (new, old);
        if new == 200 && old != 200 {
            None
        } else {
            Some(format!(
                "Reverb did not take the new secret of app {} (new {new}, previous {old})",
                check.app_id
            ))
        }
    })?;
    Ok(json!({
        "revision": snapshot["revision"],
        "app_id": check.app_id,
        "rotated": true,
        "new_secret_status": statuses.0,
        "previous_secret_status": statuses.1,
    }))
}

/// `websocket.runtime_read`: the runtime state the node keeps from Reverb's boots and reports.
pub fn runtime_read(ctx: &Context, _params: &Value) -> Result<Value, String> {
    let runtime = crate::observer::websocket_runtime::load(&ctx.roles);
    let mut value = serde_json::to_value(&runtime).map_err(|e| e.to_string())?;
    if let Some(map) = value.as_object_mut() {
        map.remove("boots");
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_follow_pusher() {
        // HMAC-SHA256 of "GET\n<path>\n<sorted query>", checked against Python's hmac.
        let q = signed_query(
            "GET",
            "/apps/3/channels",
            "278d425bdf160c739803",
            "7ad3773142a6692b25b8",
            1353088179,
        );
        assert_eq!(
            q,
            "auth_key=278d425bdf160c739803&auth_timestamp=1353088179&auth_version=1.0\
             &auth_signature=1cafa6382331c976588eb6bd3925a988e4158402be06c4626d0e97d2981f5382"
        );
    }

    fn rotation(secret: &str, previous: &str) -> Value {
        json!({
            "snapshot": {"schema_version": 1, "epoch": "e", "revision": 3,
                "apps": [{"app_id": "101", "key": "k1", "secret": "s2"}]},
            "check": {"app_id": "101", "key": "k1", "secret": secret, "previous_secret": previous},
        })
    }

    #[test]
    fn a_rotation_names_the_new_secret_the_snapshot_holds() {
        let ctx = crate::executor::tests::ctx();
        assert_eq!(
            app_rotate(&ctx, &rotation("s3", "s1")).unwrap_err(),
            "params.snapshot does not hold app 101 with the new secret"
        );
        assert_eq!(
            app_rotate(&ctx, &rotation("s2", "s2")).unwrap_err(),
            "params.check.previous_secret must differ from the new secret"
        );
        assert_eq!(
            app_rotate(&ctx, &rotation("s2", "")).unwrap_err(),
            "params.check.previous_secret is required"
        );
        assert!(holds_secret(
            &rotation("s2", "s1")["snapshot"],
            &check_param(&rotation("s2", "s1")["check"]).unwrap()
        ));
    }

    #[test]
    fn the_runtime_read_answers_no_boot_history() {
        let ctx = crate::executor::tests::ctx();
        let runtime = runtime_read(&ctx, &Value::Null).unwrap();
        assert_eq!(runtime["boot_id"], Value::Null);
        assert!(runtime.get("boots").is_none());
    }

    #[test]
    fn a_lower_revision_of_the_same_epoch_is_superseded() {
        let held = json!({"epoch": "e1", "revision": 5});
        assert_eq!(
            superseded(&held, &json!({"epoch": "e1", "revision": 4})).as_deref(),
            Some("websocket.registry_superseded: the node holds revision 5, newer than 4")
        );
        // A resend of the same revision and a newer one apply; a new epoch starts over.
        assert!(superseded(&held, &json!({"epoch": "e1", "revision": 5})).is_none());
        assert!(superseded(&held, &json!({"epoch": "e1", "revision": 6})).is_none());
        assert!(superseded(&held, &json!({"epoch": "e2", "revision": 1})).is_none());
    }

    #[test]
    fn the_node_refuses_a_lower_revision_than_it_holds() {
        let path = std::env::temp_dir().join(format!("orbit-snapshot-{}", uuid::Uuid::new_v4()));
        let path = path.to_str().unwrap();
        let sent = json!({"schema_version": 1, "epoch": "e1", "revision": 6, "apps": []});
        // Nothing held yet: the first snapshot applies.
        assert!(refuse_superseded(path, &sent).is_ok());
        fs::write(
            path,
            r#"{"schema_version":1,"epoch":"e1","revision":7,"apps":[]}"#,
        )
        .unwrap();
        let err = refuse_superseded(path, &sent).unwrap_err();
        assert!(err.starts_with("websocket.registry_superseded:"), "{err}");
        fs::remove_file(path).unwrap();
    }

    /// A registry of `revision` with enough apps that a partly written snapshot would not parse.
    fn registry(revision: i64) -> Value {
        let apps: Vec<Value> = (0..2000)
            .map(|n| json!({"app_id": format!("{n}"), "key": format!("k{revision}x{n}"), "secret": "s"}))
            .collect();
        json!({"schema_version": 1, "epoch": "e1", "revision": revision, "apps": apps})
    }

    #[test]
    fn parallel_applies_end_at_the_newest_revision_with_an_intact_snapshot() {
        let mode = FileMode {
            owner: None,
            mode: 0o640,
        };
        let (older, newer) = (registry(2), registry(3));
        for _ in 0..200 {
            let dir = std::env::temp_dir().join(format!("orbit-registry-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&dir).unwrap();
            let path = dir.join("snapshot.json");
            let path = path.to_str().unwrap();
            fs::write(path, serde_json::to_vec(&registry(1)).unwrap()).unwrap();
            let start = std::sync::Barrier::new(2);
            let (late, newest) = std::thread::scope(|scope| {
                let late = scope.spawn(|| {
                    start.wait();
                    publish_registry(path, &older, mode).map(drop)
                });
                let newest = scope.spawn(|| {
                    start.wait();
                    publish_registry(path, &newer, mode).map(drop)
                });
                (late.join().unwrap(), newest.join().unwrap())
            });
            newest.expect("the newest revision applies");
            if let Err(refusal) = late {
                assert!(
                    refusal.starts_with("websocket.registry_superseded:"),
                    "{refusal}"
                );
            }
            let held: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert_eq!(
                held["revision"], 3,
                "an older revision overwrote the newest"
            );
            assert!(held == newer, "the snapshot is intact");
            assert_eq!(
                fs::read_dir(&dir).unwrap().count(),
                2,
                "snapshot and lock only"
            );
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn the_listener_binds_the_private_address_and_the_bridge() {
        let site = listener_site(
            "reverb.omega",
            &["10.0.0.7".parse().unwrap(), "10.253.0.1".parse().unwrap()],
            8790,
        );
        assert!(
            site.contains(
                "https://reverb.omega:8443 {\n\tbind 10.0.0.7 10.253.0.1\n\ttls internal\n"
            )
        );
        assert!(site.contains("reverse_proxy 127.0.0.1:8790\n"));
    }

    #[test]
    fn the_listener_rejects_internal_paths_with_403() {
        let site = listener_site(
            "reverb.orbit",
            &["10.0.0.7".parse().unwrap(), "10.253.0.1".parse().unwrap()],
            8790,
        );
        assert_eq!(
            site,
            "# Managed by Orbit. websocket.registry_apply rewrites this file. Reverb's listener for Instances.\n\
             https://reverb.orbit:8443 {\n\
             \tbind 10.0.0.7 10.253.0.1\n\
             \ttls internal\n\
             \thandle /internal/* {\n\
             \t\trespond 403\n\
             \t}\n\
             \thandle {\n\
             \t\treverse_proxy 127.0.0.1:8790\n\
             \t}\n\
             }\n"
        );
    }

    #[test]
    fn snapshots_are_checked() {
        assert!(
            check_snapshot(&json!({"schema_version": 1, "epoch": "e", "revision": 2, "apps": []}))
                .is_ok()
        );
        assert!(
            check_snapshot(&json!({"schema_version": 1, "epoch": "", "revision": 2, "apps": []}))
                .is_err()
        );
        assert!(
            check_snapshot(&json!({"schema_version": 1, "epoch": "e", "revision": 0, "apps": []}))
                .is_err()
        );
    }

    #[test]
    fn the_notification_token_comes_from_the_env_file() {
        let path = std::env::temp_dir().join(format!("orbit-registry-env-{}", std::process::id()));
        fs::write(&path, "REVERB_NOTIFICATION_TOKEN=b\n").unwrap();
        assert_eq!(notification_token(path.to_str().unwrap()).unwrap(), "b");
        fs::write(&path, "X=1\n").unwrap();
        assert!(notification_token(path.to_str().unwrap()).is_err());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn destroy_requires_confirmed_runtime_revision_and_404() {
        use crate::observer::websocket_runtime::{REPORT_FRESH_SECS, Runtime};
        let now = chrono::Utc::now();
        let serving = |epoch: &str, rev: i64, age_secs: i64| Runtime {
            epoch: Some(epoch.into()),
            applied_revision: Some(rev),
            state: Some("serving".into()),
            reported_at: Some((now - chrono::TimeDelta::seconds(age_secs)).to_rfc3339()),
            ..Runtime::default()
        };

        // Stale-404 destroy: Reverb is still on rev 2, answers 404 for temp-app at rev 5 -> NOT confirmed.
        let stale = serving("e1", 2, 0);
        assert!(
            check_app_confirmed(false, "temp", "e1", 5, &stale, now, || Ok(404)).is_err(),
            "a 404 from an older revision must not confirm destroy"
        );

        // Unreported, wrong-epoch, starting, or stale-timestamp runtime -> NOT confirmed even on 404.
        for (label, rt) in [
            ("none", Runtime::default()),
            ("wrong epoch", serving("e0", 5, 0)),
            ("stale report", serving("e1", 5, REPORT_FRESH_SECS)),
            (
                "starting",
                Runtime {
                    state: Some("starting".into()),
                    ..serving("e1", 5, 0)
                },
            ),
        ] {
            assert!(
                check_app_confirmed(false, "temp", "e1", 5, &rt, now, || Ok(404)).is_err(),
                "{label} runtime must not confirm destroy"
            );
        }

        // Confirmed runtime at rev 5: any non-404 status (200, 401, 403, 500, 503) or network error is NOT confirmed.
        let fresh = serving("e1", 5, 0);
        for code in [200, 401, 403, 500, 503] {
            assert!(
                check_app_confirmed(false, "temp", "e1", 5, &fresh, now, || Ok(code)).is_err(),
                "status {code} must not confirm destroy"
            );
        }
        assert!(
            check_app_confirmed(false, "temp", "e1", 5, &fresh, now, || Err("down".into()))
                .is_err()
        );

        // Confirmed runtime at rev 5 (or newer) + 404 -> confirmed.
        assert_eq!(
            check_app_confirmed(false, "temp", "e1", 5, &fresh, now, || Ok(404)),
            Ok(404)
        );
        let newer = serving("e1", 6, 0);
        assert_eq!(
            check_app_confirmed(false, "temp", "e1", 5, &newer, now, || Ok(404)),
            Ok(404)
        );

        // Create (`present: true`): only 200 confirms; any other status fails.
        assert_eq!(
            check_app_confirmed(true, "app", "e1", 4, &stale, now, || Ok(200)),
            Ok(200)
        );
        for code in [401, 403, 404, 500, 503] {
            assert!(
                check_app_confirmed(true, "app", "e1", 4, &fresh, now, || Ok(code)).is_err(),
                "status {code} must not confirm create"
            );
        }
    }

    #[test]
    fn destroy_poll_rejects_stale_404_until_runtime_confirms_revision() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};

        use crate::observer::websocket_runtime::{Runtime, state_path};

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let code = Arc::new(AtomicU16::new(404));
        let stop = Arc::new(AtomicBool::new(false));
        let server = {
            let code = Arc::clone(&code);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let mut buf = [0u8; 1024];
                            let _ = stream.read(&mut buf);
                            let status = if buf.starts_with(b"POST ") {
                                200
                            } else {
                                code.load(Ordering::Relaxed)
                            };
                            let _ = write!(
                                stream,
                                "HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            );
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            })
        };

        let mut ctx = crate::executor::tests::ctx();
        ctx.roles.websocket_port = port;
        fs::create_dir_all(&ctx.roles.state).unwrap();
        let write_runtime = |rev: i64| {
            let rt = Runtime {
                epoch: Some("e1".into()),
                applied_revision: Some(rev),
                state: Some("serving".into()),
                reported_at: Some(chrono::Utc::now().to_rfc3339()),
                ..Runtime::default()
            };
            fs::write(state_path(&ctx.roles), serde_json::to_vec(&rt).unwrap()).unwrap();
        };
        let check = Check {
            app_id: "temp1",
            key: "k1",
            secret: "s1",
        };
        let run_poll = |wait: Duration| -> Result<u16, String> {
            let mut got = 0;
            poll_applied(
                port,
                "Bearer tok",
                r#"{"epoch":"e1","revision":5}"#,
                wait,
                Duration::from_millis(20),
                || {
                    let rt = crate::observer::websocket_runtime::load(&ctx.roles);
                    match check_app_confirmed(
                        false,
                        check.app_id,
                        "e1",
                        5,
                        &rt,
                        chrono::Utc::now(),
                        || answer(signed_status(port, &check, check.secret)),
                    ) {
                        Ok(c) => {
                            got = c;
                            None
                        }
                        Err(missing) => Some(missing),
                    }
                },
            )?;
            Ok(got)
        };

        // Reverb still on rev 2 returning 404 -> poll times out without confirming rev 5.
        write_runtime(2);
        let err = run_poll(Duration::from_millis(80)).unwrap_err();
        assert!(err.contains("Reverb did not report revision 5"), "{err}");

        // Reverb reports rev 5, but returns 503 -> still not confirmed.
        write_runtime(5);
        code.store(503, Ordering::Relaxed);
        let err = run_poll(Duration::from_millis(80)).unwrap_err();
        assert!(err.contains("Reverb answered 503, expected 404"), "{err}");

        // Reverb reports rev 5 and returns 404 -> confirmed.
        code.store(404, Ordering::Relaxed);
        assert_eq!(run_poll(Duration::from_millis(200)), Ok(404));

        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        let _ = fs::remove_dir_all(&ctx.roles.state);
    }
}
