//! `websocket.registry_apply`: Reverb serves the registry the Gateway sent.
//!
//! The agent writes the snapshot where the node's Caddy serves it as Reverb's registry
//! endpoint, sends Reverb Orbit's revision hint (`/internal/orbit/registry-changed`) so it pulls
//! at once, and checks the change over Pusher's HTTP API: a signed request for the app answers
//! 200 once Reverb serves it, and stops answering 200 once Reverb dropped it.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use super::{Context, roles::caddy, roles::websocket};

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

fn group_id(name: &str) -> Result<u32, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: getgrnam reads a NUL-terminated name; the gid is copied out at once.
    let gr = unsafe { libc::getgrnam(c.as_ptr()) };
    if gr.is_null() {
        return Err(format!("no group {name}"));
    }
    Ok(unsafe { (*gr).gr_gid })
}

/// Writes the snapshot (root, readable by the Caddy group) by rename.
fn publish(path: &str, content: &[u8], gid: u32) -> Result<(), String> {
    let tmp = format!("{path}.new");
    let _ = fs::remove_file(&tmp);
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(&tmp)
        .map_err(|e| format!("write {tmp}: {e}"))?;
    f.write_all(content)
        .map_err(|e| format!("write {tmp}: {e}"))?;
    std::os::unix::fs::chown(&tmp, Some(0), Some(gid)).map_err(|e| e.to_string())?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o640)).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| format!("publish {path}: {e}"))
}

pub fn registry_apply(ctx: &Context, params: &Value) -> Result<Value, String> {
    let s = &ctx.roles;
    let snapshot = &params["snapshot"];
    check_snapshot(snapshot)?;
    let check = &params["check"];
    let field = |k: &str| {
        check[k]
            .as_str()
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphanumeric()))
            .ok_or_else(|| format!("params.check.{k} is required"))
    };
    let (app_id, key, secret) = (field("app_id")?, field("key")?, field("secret")?);
    let present = check["present"]
        .as_bool()
        .ok_or("params.check.present must be a boolean")?;

    let body = serde_json::to_vec(snapshot).map_err(|e| e.to_string())?;
    publish(
        &websocket::snapshot_path(s),
        &body,
        group_id(&caddy::user(s))?,
    )?;

    let token = notification_token(&websocket::notification_env(s))?;
    let bearer = format!("Bearer {token}");
    let hint = json!({"epoch": snapshot["epoch"], "revision": snapshot["revision"]}).to_string();
    let port = s.websocket_port;
    let path = format!("/apps/{app_id}/channels");
    let deadline = Instant::now() + APPLY_WAIT;
    loop {
        // Reverb may be restarting (a new epoch restarts it); keep hinting until it serves.
        let _ = http(
            port,
            "POST",
            "/internal/orbit/registry-changed",
            &[
                ("Authorization", &bearer),
                ("Content-Type", "application/json"),
            ],
            &hint,
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let query = signed_query("GET", &path, key, secret, now);
        let last = match http(port, "GET", &format!("{path}?{query}"), &[], "") {
            Ok(status) if (status == 200) == present => {
                return Ok(json!({
                    "revision": snapshot["revision"],
                    "app_id": app_id,
                    "served": present,
                    "status": status,
                }));
            }
            Ok(status) => format!("Reverb answered {status}"),
            Err(e) => format!("Reverb is unreachable: {e}"),
        };
        if Instant::now() >= deadline {
            let want = if present { "serve" } else { "drop" };
            return Err(format!(
                "Reverb did not {want} app {app_id} within {}s ({last})",
                APPLY_WAIT.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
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
}
