//! `instance.sync_environment`: the Instance's stored `.env` values, written into its `.env` (`env:update`, `env:sync`).
//!
//! Each key's line gets the Gateway's value through Orbit's `.env` editor ([`orbit_host::dotenv_edit`]); every other line,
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

use std::time::{Duration, Instant};

use orbit_incus::{FileOwner, FilePath, Inner, Local};
use serde::Deserialize;
use serde_json::{Value, json};

use super::attach::refresh_on;
use super::incus::exec_private;
use super::{AGENT_UID, APP_GID, Context, container_name, in_workspace, project};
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
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    if p.set.is_empty() && p.remove.is_empty() {
        return Err("params.set names no key".into());
    }
    if p.replace && !p.remove.is_empty() {
        return Err("params.remove does not go with replace".into());
    }
    dotenv_check(&p.set, &p.remove)?;
    Ok(p)
}

/// Params [`Params`]. Answers `{environment: {status, written, added, kept, unchanged, removed}, restarted}`: key names,
/// never a value.
pub fn sync_environment(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p = checked_params(params)?;
    let incus = Inner::node(None).map_err(|error| error.code)?;
    sync_container(&incus, &Local::default(), &ctx.roles, p)
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn sync_container(
    incus: &Inner,
    client: &Local,
    settings: &Settings,
    p: Params,
) -> Result<Value, String> {
    let project = project(settings);
    let name = container_name(p.instance_id);
    let status = incus
        .status(&project, &name, deadline())
        .map_err(|error| error.code)?
        .ok_or_else(|| format!("container {name} not found"))?;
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
    let mut restarted = Vec::new();
    let status = if let Some((content, owner)) = &changed {
        publish(client, &project, &name, &file, content, *owner)?;
        restarted = refresh_on(client, settings, &project, &name, &p.application)
            .map_err(|error| format!("env.runtime_refresh_failed: {error}"))?;
        "changed"
    } else {
        "unchanged"
    };
    let mut environment = serde_json::to_value(&report).map_err(|e| e.to_string())?;
    environment["status"] = json!(status);
    Ok(json!({"environment": environment, "restarted": restarted}))
}

/// Stage privately because Incus sets a new file's mode after transferring its contents.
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
    let directory = format!("{file}.orbit-new-{}", uuid::Uuid::new_v4());
    let staged = format!("{directory}/content");
    let directory_path =
        FilePath::new(project, name, &directory).map_err(|error| failed(error.code))?;
    let staged_path = FilePath::new(project, name, &staged).map_err(|error| failed(error.code))?;
    let private = FileOwner {
        uid: 0,
        gid: 0,
        mode: 0o700,
    };
    client
        .make_dir(directory_path, private, deadline())
        .map_err(|error| failed(error.code))?;
    let result = client
        .put_file(
            staged_path,
            owner,
            content.len() as u64,
            content,
            deadline(),
        )
        .map_err(|error| failed(error.code))
        .and_then(|()| {
            exec_private(
                client,
                project,
                name,
                "/",
                30,
                &["mv", "-f", "-T", "--", &staged, file],
            )
            .map(drop)
            .map_err(|error| format!("env.write_failed: {error}"))
        });
    if result.is_err() {
        let _ = client.delete_file(staged_path, deadline());
    }
    let _ = client.delete_file(directory_path, deadline());
    result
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
        }
    }

    #[test]
    fn a_frozen_container_is_refused_before_any_file_access() {
        let fake = orbit_incus::fake::Fake::new();
        let s = settings("orbit-test");
        let target = format!("/1.0/instances/instance-7?project={}", project(&s));
        fake.insert(&target, json!({"status": "Frozen"}));
        let socket = fake.socket();
        let error = sync_container(
            &Inner::node(Some(&socket)).unwrap(),
            &Local::at(&socket),
            &s,
            params(),
        )
        .unwrap_err();
        assert!(error.starts_with("process.target_inactive:"));
        let calls = fake.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].target, target);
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
