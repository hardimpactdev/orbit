//! `instance.sync_environment`: the Instance's stored `.env` values, written into its `.env` (`env:update`, `env:sync`).
//!
//! Each key's line gets the Hub's value through Orbit's `.env` editor ([`orbit_host::dotenv_edit`]); every other line,
//! comment and blank line stays byte for byte, so a key someone added by hand survives. A missing `.env` is made, as the
//! create makes it (`agent`, group 33, 0640). A link or any other entry that is not a regular file is refused. After a
//! change, Laravel's cached configuration goes and the Instance's running units restart, so the app reads the new value.
//!
//! With `replace` (`env:sync --force`, as in Orbit) the file holds exactly the given keys afterwards: every other line
//! goes, and the answer names the keys that went.
//! The container's separate `/etc/orbit/instance.env` is managed by `instance.dev_env`.
//!
//! `remove` names lines Orbit wrote that must go (a Route rollback withdrawing an `APP_URL` the Instance never stored),
//! each by its key and the SHA-256 of `KEY=value` as written, so no value travels for it. A line someone changed stays.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use orbit_incus::{FileOwner, FilePath, Inner, Local};
use orbit_proto::websocket_apps::InstanceEnv;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::attach::refresh_on;
use super::{AGENT_UID, APP_GID, Context, container_name, in_workspace};
use crate::executor::roles::Settings;
use orbit_host::{
    DotenvPair as Pair, DotenvReport as Report, DotenvWritten as Written, dotenv_check,
    dotenv_edit, dotenv_keys,
};

#[derive(Deserialize)]
struct Params {
    instance_id: u64,
    /// The application folder, which holds `.env`.
    application: String,
    /// Keys to write, each value as its line holds it after `=`. Secrets.
    set: Vec<Pair>,
    /// Lines Orbit wrote that must go, by key and fingerprint.
    #[serde(default)]
    remove: Vec<Written>,
    /// Write exactly `set`, dropping every other line.
    #[serde(default)]
    replace: bool,
    /// Rotation stages this projection on the host if the guest is asleep.
    #[serde(default)]
    websocket_generation: Option<i64>,
}

/// The file to write, with its owner, or `None` when every byte already matches; and what happened to each key.
type Edit = (Option<(Vec<u8>, FileOwner)>, Report);

/// The owner a new `.env` gets, as the create writes it.
fn new_owner() -> FileOwner {
    FileOwner {
        uid: AGENT_UID,
        gid: APP_GID,
        mode: 0o640,
    }
}

/// The file holding exactly `set`, in its order, with the existing owner; and the report: `written` for every key,
/// `removed` for each key of the old file that `set` does not name.
fn replaced(existing: Option<(Vec<u8>, FileOwner)>, set: &[Pair]) -> Edit {
    let (old, owner) = existing.unwrap_or_else(|| (Vec::new(), new_owner()));
    let text: String = set
        .iter()
        .map(|p| format!("{}={}\n", p.key, p.value))
        .collect();
    let removed = dotenv_keys(&old)
        .into_iter()
        .filter(|key| !set.iter().any(|pair| pair.key == *key))
        .collect();
    let report = Report {
        written: set.iter().map(|p| p.key.clone()).collect(),
        removed,
        ..Report::default()
    };
    let changed = (text.as_bytes() != old.as_slice()).then(|| (text.into_bytes(), owner));
    (changed, report)
}

/// The file after the edit, with its owner, or `None` when every byte already matches; and what happened to each key.
/// `existing` is the file as read, `None` when there is none.
fn plan(
    existing: Option<(Vec<u8>, FileOwner)>,
    set: &[Pair],
    remove: &[Written],
) -> Result<Edit, String> {
    let (bytes, owner, made) = match existing {
        Some((bytes, owner)) => (bytes, owner, false),
        None => (Vec::new(), new_owner(), true),
    };
    let (changed, report) = dotenv_edit(&bytes, set, remove)?;
    let changed = match changed {
        Some(mut out) => {
            if made && !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            Some(out)
        }
        None => None,
    };
    Ok((changed.map(|out| (out, owner)), report))
}

fn checked_params(params: &Value) -> Result<Params, String> {
    let p: Params = serde_json::from_value(params.clone())
        .map_err(|_| "env.configuration_invalid: invalid action input")?;
    check(&p)?;
    Ok(p)
}

fn check(p: &Params) -> Result<(), String> {
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    if p.set.is_empty() && p.remove.is_empty() {
        return Err("params.set names no key".into());
    }
    if p.websocket_generation.is_some() && (p.replace || !p.remove.is_empty()) {
        return Err("invalid websocket environment update".into());
    }
    if p.replace && !p.remove.is_empty() {
        return Err("params.remove does not go with replace".into());
    }
    dotenv_check(&p.set, &p.remove)
}

/// Params [`Params`]. Answers `{environment: {status, written, added, kept, unchanged, removed}, restarted}`: key names,
/// never a value.
pub fn sync_environment(ctx: &Context, params: &Value) -> Result<Value, String> {
    sync_params(ctx, checked_params(params)?, &mut || Ok(()))
}

/// Updates the application .env for a Route domain staged while the Instance slept.
pub(super) fn set_route_app_url(
    ctx: &Context,
    instance_id: u64,
    application: &str,
    domain: &str,
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let params = Params {
        instance_id,
        application: application.into(),
        set: vec![Pair {
            key: "APP_URL".into(),
            value: format!("https://{domain}"),
            instead_of: None,
        }],
        remove: Vec::new(),
        replace: false,
        websocket_generation: None,
    };
    check(&params)?;
    sync_params(ctx, params, ready).map(drop)
}

fn sync_params(
    ctx: &Context,
    p: Params,
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Value, String> {
    let incus = Inner::node(None).map_err(|error| error.code)?;
    sync_container(&incus, &Local::default(), &ctx.roles, p, ready)
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn sync_container(
    incus: &Inner,
    client: &Local,
    settings: &Settings,
    p: Params,
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Value, String> {
    let project = super::project_of(settings, p.instance_id)?;
    let name = container_name(p.instance_id);
    let status = incus
        .status(&project, &name, deadline())
        .map_err(|error| error.code)?
        .ok_or_else(|| format!("container {name} not found"))?;
    if matches!(status.as_str(), "Frozen" | "Stopped")
        && let Some(generation) = p.websocket_generation
    {
        keep_websocket(
            settings,
            p.instance_id,
            &InstanceEnv {
                generation,
                application: p.application,
                values: p
                    .set
                    .into_iter()
                    .map(|pair| (pair.key, pair.value))
                    .collect(),
            },
        )?;
        return Ok(json!({"environment": {"status": "asleep"}}));
    }
    if status != "Running" {
        return Err(format!(
            "process.target_inactive: container {name} is not running"
        ));
    }
    let file = format!("{}/.env", p.application);
    let path = FilePath::new(&project, &name, &file).map_err(|error| error.code)?;
    let mut bytes = Vec::new();
    let existing = client
        .get_file(path, &mut bytes, deadline())
        .map_err(|error| {
            format!(
                "env.file_unsafe: cannot read the application .env ({})",
                error.code
            )
        })?
        .map(|owner| (bytes, owner));
    let (changed, report) = if p.replace {
        replaced(existing, &p.set)
    } else {
        plan(existing, &p.set, &p.remove)
            .map_err(|e| format!("env.configuration_invalid: {file}: {e}"))?
    };
    if p.websocket_generation.is_some() && !report.kept.is_empty() {
        return Err("env.write_failed: the application .env kept a websocket reference".into());
    }
    // A previous wake may have written the file but failed to refresh its services.
    let pending = p.websocket_generation.is_some()
        && websocket_path(settings, p.instance_id)
            .try_exists()
            .map_err(|error| error.to_string())?;
    let restarted = if changed.is_some() || pending {
        // A failed readiness check must leave the change visible to the next wake.
        ready()?;
        if let Some((content, owner)) = &changed {
            publish(client, &project, &name, &file, content, *owner)?;
        }
        refresh_on(client, settings, &project, &name, &p.application)
            .map_err(|error| format!("env.runtime_refresh_failed: {error}"))?
    } else {
        Vec::new()
    };
    let status = if changed.is_some() {
        "changed"
    } else {
        "unchanged"
    };
    if p.websocket_generation.is_some() {
        drop_websocket(settings, p.instance_id)?;
    }
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(status);
    Ok(json!({"environment": environment, "restarted": restarted}))
}

fn websocket_path(settings: &Settings, instance: u64) -> PathBuf {
    PathBuf::from(&settings.state)
        .join("websocket-env")
        .join(format!("{instance}.json"))
}

fn keep_websocket(settings: &Settings, instance: u64, env: &InstanceEnv) -> Result<(), String> {
    let path = websocket_path(settings, instance);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    }
    let bytes =
        Zeroizing::new(serde_json::to_vec(env).map_err(|_| "encode websocket environment")?);
    orbit_host::file_publish(
        &path,
        &bytes,
        orbit_host::FileMode {
            owner: None,
            mode: 0o600,
        },
    )
    .map_err(|error| format!("stage websocket environment: {error}"))
}

pub(super) fn drop_websocket(settings: &Settings, instance: u64) -> Result<(), String> {
    match std::fs::remove_file(websocket_path(settings, instance)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.to_string()),
        _ => Ok(()),
    }
}

pub(super) fn pending_websocket(
    settings: &Settings,
    instance: u64,
) -> Result<Option<InstanceEnv>, String> {
    match std::fs::read(websocket_path(settings, instance)) {
        Ok(bytes) => serde_json::from_slice(&Zeroizing::new(bytes))
            .map(Some)
            .map_err(|_| "read pending websocket environment".into()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

pub(super) fn apply_websocket(
    ctx: &Context,
    instance: u64,
    env: &InstanceEnv,
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), String> {
    let p = Params {
        instance_id: instance,
        application: env.application.clone(),
        set: env
            .values
            .iter()
            .map(|(key, value)| Pair {
                key: key.clone(),
                value: value.clone(),
                instead_of: None,
            })
            .collect(),
        remove: Vec::new(),
        replace: false,
        websocket_generation: Some(env.generation),
    };
    check(&p)?;
    let out = sync_params(ctx, p, ready)?;
    match out["environment"]["status"].as_str() {
        Some("changed" | "unchanged") => Ok(()),
        _ => {
            Err("env.write_failed: the guest did not take the websocket environment on wake".into())
        }
    }
}

/// Publishes the application `.env` with [`Local::publish_file`].
fn publish(
    client: &Local,
    project: &str,
    name: &str,
    file: &str,
    content: &[u8],
    owner: FileOwner,
) -> Result<(), String> {
    let failed =
        |reason| format!("env.write_failed: cannot publish the application .env ({reason})");
    let target = FilePath::new(project, name, file).map_err(|error| failed(error.code))?;
    client
        .publish_file(target, owner, content, deadline())
        .map_err(|error| failed(error.code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    use crate::executor::roles::tests::settings;

    const APP: &str = "/srv/workspace";
    const SECRET: &str = "fixture-env-secret-4711";

    fn params() -> Params {
        Params {
            instance_id: 7,
            application: APP.into(),
            set: vec![pair("APP_URL", SECRET)],
            remove: Vec::new(),
            replace: false,
            websocket_generation: None,
        }
    }

    #[test]
    fn a_frozen_container_is_refused_before_any_file_access() {
        let fake = orbit_incus::fake::Fake::new();
        let s = settings("orbit-test");
        let target = format!(
            "/1.0/instances/instance-7?project={}",
            super::super::project(&s)
        );
        fake.insert(&target, json!({"status": "Frozen"}));
        let socket = fake.socket();
        let error = sync_container(
            &Inner::node(Some(&socket)).unwrap(),
            &Local::at(&socket),
            &s,
            params(),
            &mut || Ok(()),
        )
        .unwrap_err();
        assert!(error.starts_with("process.target_inactive:"));
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].target, target);
    }

    #[test]
    fn rotation_stages_the_new_environment_without_touching_a_frozen_guest() {
        use std::os::unix::fs::PermissionsExt as _;
        let fake = orbit_incus::fake::Fake::new();
        let dir = tempfile::tempdir().unwrap();
        let mut settings = settings("orbit-test");
        settings.state = dir.path().to_str().unwrap().to_owned();
        let target = format!(
            "/1.0/instances/instance-7?project={}",
            super::super::project(&settings)
        );
        fake.insert(&target, json!({"status": "Frozen"}));
        let socket = fake.socket();
        let mut update = params();
        update.set = vec![pair("REVERB_APP_SECRET", SECRET)];
        update.websocket_generation = Some(2);
        let out = sync_container(
            &Inner::node(Some(&socket)).unwrap(),
            &Local::at(&socket),
            &settings,
            update,
            &mut || Ok(()),
        )
        .unwrap();

        assert_eq!(out["environment"]["status"], "asleep");
        assert_eq!(fake.calls().len(), 1);
        let pending = pending_websocket(&settings, 7).unwrap().unwrap();
        assert_eq!(pending.generation, 2);
        assert!(pending.values["REVERB_APP_SECRET"] == SECRET);
        assert_eq!(
            std::fs::metadata(websocket_path(&settings, 7))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn websocket_wake_waits_only_for_a_change_or_pending_refresh() {
        let fake = orbit_incus::fake::Fake::new();
        let dir = tempfile::tempdir().unwrap();
        let mut s = settings("orbit-test");
        s.state = dir.path().to_str().unwrap().to_owned();
        let project = super::super::project(&s);
        fake.insert(
            &format!("/1.0/instances/instance-7?project={project}"),
            json!({"status": "Running"}),
        );
        let url = format!(
            "/1.0/instances/instance-7/files?project={project}&path=%2Fsrv%2Fworkspace%2F.env"
        );
        fake.put_guest_file(&url, (1000, 1000, 0o600), b"REVERB_APP_ID=current\n");
        let socket = fake.socket();
        let apply = |value| {
            let mut update = params();
            update.set = vec![pair("REVERB_APP_ID", value)];
            update.websocket_generation = Some(2);
            sync_container(
                &Inner::node(Some(&socket)).unwrap(),
                &Local::at(&socket),
                &s,
                update,
                &mut || Err("waiting for systemd".into()),
            )
        };
        assert_eq!(
            apply("current").unwrap()["environment"]["status"],
            "unchanged"
        );
        assert_eq!(apply("changed").unwrap_err(), "waiting for systemd");
        keep_websocket(
            &s,
            7,
            &InstanceEnv {
                generation: 2,
                application: APP.into(),
                values: Default::default(),
            },
        )
        .unwrap();
        assert_eq!(apply("current").unwrap_err(), "waiting for systemd");
        assert!(pending_websocket(&s, 7).unwrap().is_some());
    }

    /// Reads one typed client request without needing an Incus daemon.
    fn request(listener: &UnixListener) -> (UnixStream, String, Vec<u8>) {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut stream);
        let mut headers = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            headers.push_str(&line);
        }
        let length = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find_map(|(key, value)| {
                key.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap_or(0);
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        (stream, headers, body)
    }

    fn respond(mut stream: UnixStream, status: &str, headers: &str, body: &str) {
        // The client rejects a symlink from its headers and can close before a separate body write.
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    }

    fn mock_sync(serve_files: impl FnOnce(UnixListener) + Send + 'static) -> Result<Value, String> {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("incus.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let worker = std::thread::spawn(move || {
            let (stream, head, _) = request(&listener);
            assert!(head.starts_with("GET /1.0/instances/instance-7?project="));
            respond(
                stream,
                "200 OK",
                "",
                r#"{"type":"sync","metadata":{"status":"Running"}}"#,
            );
            serve_files(listener);
        });
        let socket = socket.to_str().unwrap();
        let result = sync_container(
            &Inner::node(Some(socket)).unwrap(),
            &Local::at(socket),
            &settings("orbit-test"),
            params(),
            &mut || Ok(()),
        );
        worker.join().unwrap();
        result
    }

    #[test]
    fn a_dotenv_link_to_the_managed_domain_file_is_refused() {
        let error = mock_sync(|listener| {
            let (stream, head, _) = request(&listener);
            assert!(head.starts_with("GET /1.0/instances/instance-7/files?project="));
            assert!(head.contains("&path=%2Fsrv%2Fworkspace%2F.env HTTP/1.0"));
            respond(stream, "200 OK", "X-Incus-type: symlink\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\nX-Incus-mode: 0777\r\n", "/etc/orbit/instance.env");
        }).unwrap_err();
        assert!(error.starts_with("env.file_unsafe:"));
        assert!(!error.contains("instance.env"));
    }

    #[test]
    fn publishes_through_a_private_staging_directory_and_redacts_a_failed_exec() {
        let error = mock_sync(|listener| {
            let (stream, head, _) = request(&listener);
            assert!(head.starts_with("GET /1.0/instances/instance-7/files?project="));
            respond(stream, "200 OK", "X-Incus-type: file\r\nX-Incus-uid: 1000\r\nX-Incus-gid: 33\r\nX-Incus-mode: 0640\r\n", "APP_URL=old\nKEEP=hand\n");

            // The destination must still be a regular file, and the guest must run for the rename.
            let (stream, head, _) = request(&listener);
            assert!(head.starts_with("HEAD /1.0/instances/instance-7/files?project="));
            assert!(head.contains("&path=%2Fsrv%2Fworkspace%2F.env HTTP/1.0"));
            respond(stream, "200 OK", "X-Incus-type: file\r\nX-Incus-uid: 1000\r\nX-Incus-gid: 33\r\nX-Incus-mode: 0640\r\n", "");
            let (stream, head, _) = request(&listener);
            assert!(head.starts_with("GET /1.0/instances/instance-7?project="));
            respond(stream, "200 OK", "", r#"{"type":"sync","metadata":{"status":"Running"}}"#);

            let (stream, head, _) = request(&listener);
            assert!(head.starts_with("POST /1.0/instances/instance-7/files?project="));
            assert!(head.contains("&path=%2Fsrv%2Fworkspace%2F.env.orbit-new-"));
            let staged = head.split_once("&path=").unwrap().1.split_whitespace().next().unwrap();
            let head_lower = head.to_ascii_lowercase();
            assert!(head_lower.contains("x-incus-type: directory\r\n"));
            assert!(head_lower.contains("x-incus-mode: 0700\r\n"));
            respond(stream, "200 OK", "", "");

            let (stream, head, body) = request(&listener);
            assert!(head.starts_with("POST /1.0/instances/instance-7/files?project="));
            assert!(head.contains(&format!("&path={staged}%2Fcontent HTTP/1.0")));
            let head = head.to_ascii_lowercase();
            assert!(head.contains("x-incus-uid: 1000\r\n"));
            assert!(head.contains("x-incus-gid: 33\r\n"));
            assert!(head.contains("x-incus-mode: 0640\r\n"));
            assert_eq!(body, format!("APP_URL={SECRET}\nKEEP=hand\n").into_bytes());
            respond(stream, "200 OK", "", "");

            // The staged copy's kind, owner and mode are read back before it is published.
            let (stream, head, _) = request(&listener);
            assert!(head.starts_with("HEAD /1.0/instances/instance-7/files?project="));
            assert!(head.contains(&format!("&path={staged}%2Fcontent HTTP/1.0")));
            respond(stream, "200 OK", "X-Incus-type: file\r\nX-Incus-uid: 1000\r\nX-Incus-gid: 33\r\nX-Incus-mode: 0640\r\n", "");

            let (stream, head, body) = request(&listener);
            assert!(head.starts_with("POST /1.0/instances/instance-7/exec?project="));
            let exec: Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(exec["record-output"], false);
            assert_eq!(exec["command"][0], "mv");
            assert_eq!(exec["command"][5], format!("{APP}/.env"));
            assert!(!exec.to_string().contains(SECRET));
            respond(stream, "500 Internal Server Error", "", &json!({"type": "error", "error": SECRET}).to_string());

            for path in [format!("{staged}%2Fcontent"), staged.to_owned()] {
                let (stream, head, _) = request(&listener);
                assert!(head.starts_with("DELETE /1.0/instances/instance-7/files?project="));
                assert!(head.contains(&format!("&path={path} HTTP/1.0")));
                respond(stream, "200 OK", "", "");
            }
        }).unwrap_err();
        assert!(error.starts_with("env.write_failed:"));
        assert!(!error.contains(SECRET));
    }

    fn pair(key: &str, value: &str) -> Pair {
        Pair {
            key: key.into(),
            value: value.into(),
            instead_of: None,
        }
    }

    fn owner() -> FileOwner {
        FileOwner {
            uid: 1000,
            gid: 1000,
            mode: 0o600,
        }
    }

    const FILE: &str = "# app\nAPP_NAME=Shop\nAPP_KEY=base64:old\n\nMINE=\"hand written\" # keep\r\nAPP_DEBUG=true\n";

    fn written(key: &str, line: &str) -> Written {
        use sha2::{Digest as _, Sha256};
        Written {
            key: key.into(),
            fingerprint: format!("{:x}", Sha256::digest(line.as_bytes())),
        }
    }

    #[test]
    fn remove_drops_the_line_orbit_wrote_and_keeps_a_changed_one() {
        let file = format!("{FILE}APP_URL=https://new.shop.orbit\n");
        let (out, report) = plan(
            Some((file.into_bytes(), owner())),
            &[],
            &[written("APP_URL", "APP_URL=https://new.shop.orbit")],
        )
        .unwrap();
        assert_eq!(String::from_utf8(out.unwrap().0).unwrap(), FILE);
        assert_eq!(report.removed, ["APP_URL"]);

        let edited = format!("{FILE}APP_URL=https://mine.test\n");
        let (out, report) = plan(
            Some((edited.into_bytes(), owner())),
            &[],
            &[written("APP_URL", "APP_URL=https://new.shop.orbit")],
        )
        .unwrap();
        assert!(out.is_none());
        assert_eq!(report.kept, ["APP_URL"]);

        let (out, _) = plan(None, &[], &[written("APP_URL", "APP_URL=x")]).unwrap();
        assert!(out.is_none(), "a missing file stays missing");
    }

    #[test]
    fn one_key_changes_only_its_line() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("APP_KEY", "base64:new")],
            &[],
        )
        .unwrap();
        let (bytes, kept) = out.unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            FILE.replace("APP_KEY=base64:old", "APP_KEY=base64:new")
        );
        assert_eq!((kept.uid, kept.gid, kept.mode), (1000, 1000, 0o600));
        assert_eq!(report.written, ["APP_KEY"]);
        assert!(report.added.is_empty() && report.kept.is_empty());
    }

    #[test]
    fn a_new_key_is_added_at_the_end_and_every_line_stays() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("NEW_KEY", "\"a b\"")],
            &[],
        )
        .unwrap();
        let text = String::from_utf8(out.unwrap().0).unwrap();
        assert_eq!(text, format!("{FILE}NEW_KEY=\"a b\"\n"));
        assert_eq!(report.added, ["NEW_KEY"]);
    }

    #[test]
    fn every_stored_key_is_written_and_a_hand_written_key_stays() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[
                pair("APP_NAME", "Shop"),
                pair("APP_KEY", "base64:new"),
                pair("APP_ENV", "development"),
            ],
            &[],
        )
        .unwrap();
        let text = String::from_utf8(out.unwrap().0).unwrap();
        assert!(text.contains("MINE=\"hand written\" # keep\r\n"));
        assert!(text.contains("APP_KEY=base64:new\n"));
        assert!(text.ends_with("APP_ENV=development\n"));
        assert_eq!(report.unchanged, ["APP_NAME"]);
        assert_eq!(report.written, ["APP_KEY"]);
        assert_eq!(report.added, ["APP_ENV"]);
    }

    #[test]
    fn a_repeat_changes_nothing() {
        let (out, report) = plan(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("APP_NAME", "Shop")],
            &[],
        )
        .unwrap();
        assert!(out.is_none());
        assert_eq!(report.unchanged, ["APP_NAME"]);
    }

    #[test]
    fn a_missing_file_is_made_as_the_create_makes_it() {
        let (out, report) = plan(None, &[pair("B", "2"), pair("A", "1")], &[]).unwrap();
        let (bytes, made) = out.unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "A=1\nB=2\n");
        assert_eq!((made.uid, made.gid, made.mode), (AGENT_UID, APP_GID, 0o640));
        assert_eq!(report.added, ["B", "A"]);
    }

    #[test]
    fn a_reference_stays_and_errors_name_no_value() {
        let file = b"DB_URL=${DB_HOST}/x\n".to_vec();
        let (out, report) = plan(
            Some((file, owner())),
            &[pair("DB_URL", "s3cret-value")],
            &[],
        )
        .unwrap();
        assert!(out.is_none());
        assert_eq!(report.kept, ["DB_URL"]);
        let multiline = b"KEY=\"one\ntwo\"\n".to_vec();
        let err = plan(
            Some((multiline, owner())),
            &[pair("KEY", "s3cret-value")],
            &[],
        )
        .unwrap_err();
        assert!(!err.contains("s3cret"), "{err}");
    }

    #[test]
    fn replace_writes_exactly_the_stored_keys_and_names_what_went() {
        let (out, report) = replaced(
            Some((FILE.as_bytes().to_vec(), owner())),
            &[pair("APP_KEY", "base64:new"), pair("APP_NAME", "Shop")],
        );
        let (bytes, kept) = out.unwrap();
        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            "APP_KEY=base64:new\nAPP_NAME=Shop\n"
        );
        assert_eq!(kept.mode, 0o600);
        assert_eq!(report.removed, ["APP_DEBUG", "MINE"]);
        let again = "APP_KEY=base64:new\nAPP_NAME=Shop\n".as_bytes().to_vec();
        let (out, _) = replaced(
            Some((again, owner())),
            &[pair("APP_KEY", "base64:new"), pair("APP_NAME", "Shop")],
        );
        assert!(out.is_none());
    }

    #[test]
    fn replace_reports_keys_without_disclosing_a_multiline_value() {
        let old = b"export  A.B = 1\n# C=1\nTOKEN=\"line one\nSecretLine=inside a value\nend\"\n";
        let (out, report) = replaced(Some((old.to_vec(), owner())), &[pair("NEW", "1")]);
        assert_eq!(out.unwrap().0, b"NEW=1\n");
        assert_eq!(report.removed, ["A.B", "TOKEN"]);
        let (out, report) = replaced(
            Some((
                b"TOKEN=\"broken\nSecretLine=inside a value".to_vec(),
                owner(),
            )),
            &[pair("NEW", "1")],
        );
        assert_eq!(out.unwrap().0, b"NEW=1\n");
        assert!(report.removed.is_empty());
    }

    #[test]
    fn params_refuse_line_breaks_and_ignore_unknown_fields() {
        assert!(
            checked_params(&json!({"instance_id": 1, "application": APP,
            "set": [{"key": "A", "value": "x\ny"}]}))
            .is_err()
        );
        assert!(
            checked_params(&json!({"instance_id": 1, "application": APP,
                "set": [{"key": "K".repeat(255), "value": "valid", "extra": true}],
                "remove": [{"key": "OTHER", "fingerprint": "0".repeat(64), "extra": true}],
                "other": [],
            }))
            .is_ok()
        );
        let error = checked_params(&json!({"instance_id": SECRET, "application": APP,
            "set": [{"key": "A", "value": SECRET}]}))
        .err()
        .unwrap();
        assert!(error.starts_with("env.configuration_invalid:"));
        assert!(!error.contains(SECRET));
    }
}
