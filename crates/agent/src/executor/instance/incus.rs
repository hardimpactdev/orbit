//! The node's Incus for the Instance actions, through `orbit-incus` (the REST API over its socket) and `orbit-host` (files
//! inside a container). Errors carry the primitive's code and its detail, which names paths and never content.

use std::time::{Duration, Instant};

use std::collections::BTreeMap;

use orbit_incus::{
    DeviceRequest, FileInfo, FileKind, FileOwner, FilePath, Inner, InstanceQuery, InstanceRead,
    InstanceRequest, InstanceState, Local, LocalCommand, Session, Socket,
};
use serde_json::json;

/// An `orbit-incus` failure as an action error.
pub fn incus_error(failure: orbit_incus::Failure) -> String {
    failure.to_string()
}

/// An `orbit-host` failure as an action error.
pub fn host_error(failure: orbit_host::Failure) -> String {
    format!("{}: {}", failure.code, failure.detail)
}

/// The node's own Incus.
fn node() -> Result<Inner, String> {
    Inner::node(None).map_err(incus_error)
}

fn after(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

/// The container as Incus holds it: status, own configuration and snapshots; `None` when it is not there.
pub fn instance(project: &str, name: &str) -> Result<Option<Present>, String> {
    let read =
        orbit_incus::instance_read(&InstanceQuery::new(project, name, 30).map_err(incus_error)?)
            .map_err(incus_error)?;
    Ok(match read {
        InstanceRead::Present {
            status,
            config,
            snapshots,
            ..
        } => Some(Present {
            status,
            config,
            snapshots: snapshots.into_iter().map(|s| s.name).collect(),
        }),
        _ => None,
    })
}

/// What [`instance`] answers of a container that is there.
#[derive(Debug)]
pub struct Present {
    pub status: String,
    pub config: std::collections::BTreeMap<String, String>,
    pub snapshots: Vec<String>,
}

/// Whether the container is there.
pub fn exists(project: &str, name: &str) -> Result<bool, String> {
    instance(project, name).map(|found| found.is_some())
}

/// The status and configuration used to locate an Instance's mounted files.
#[derive(Debug)]
#[cfg_attr(test, derive(serde::Deserialize))]
#[cfg_attr(test, serde(default))]
#[cfg_attr(test, derive(Default))]
pub struct ExpandedInstance {
    pub config: BTreeMap<String, String>,
    pub expanded_devices: BTreeMap<String, BTreeMap<String, String>>,
}

/// The container and its effective devices, including devices inherited from its profiles.
pub fn read(project: &str, name: &str) -> Result<Option<ExpandedInstance>, String> {
    let read = orbit_incus::instance_read(&InstanceQuery {
        devices: true,
        ..InstanceQuery::new(project, name, 30).map_err(incus_error)?
    })
    .map_err(incus_error)?;
    let InstanceRead::Present {
        config,
        devices: Some(devices),
        ..
    } = read
    else {
        return Ok(None);
    };
    Ok(Some(ExpandedInstance {
        config,
        expanded_devices: devices.expanded_devices,
    }))
}

/// Runs the `incus` command under `timeout <secs>` and answers its standard output. Only for what `orbit-incus` has no
/// primitive for: `export` and the resume of a frozen container. Errors name the program and its verb with
/// the tail of its standard error; other arguments stay out of them.
pub fn command(secs: u64, argv: &[&str]) -> Result<String, String> {
    let label = match argv {
        [program, verb, ..] if !verb.starts_with('-') => format!("{program} {verb}"),
        [program, ..] => (*program).to_owned(),
        [] => return Err("no command".into()),
    };
    let out = std::process::Command::new("timeout")
        .arg("--kill-after=10")
        .arg(secs.to_string())
        .args(argv)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("{label}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    if out.status.code() == Some(124) {
        return Err(format!("{label} did not finish within {secs}s"));
    }
    Err(format!(
        "{label} exited with {}: {}",
        out.status,
        tail(&String::from_utf8_lossy(&out.stderr), 5)
    ))
}

/// Runs `argv` in the container as root within `secs` and answers its standard output. A command that exits other than 0
/// fails with the tail of its standard error; its arguments, which may carry a step's command, stay out of the error.
pub fn exec(project: &str, name: &str, secs: u64, argv: &[&str]) -> Result<String, String> {
    exec_in(project, name, secs, &Session::default(), argv)
}

/// Runs a command touching secrets without putting guest output in files or errors.
pub(super) fn exec_private(
    client: &Local,
    project: &str,
    name: &str,
    cwd: &str,
    secs: u64,
    argv: &[&str],
) -> Result<Vec<u8>, String> {
    let label = argv.first().copied().unwrap_or("exec");
    let argv: Vec<String> = argv.iter().map(|arg| (*arg).into()).collect();
    let done = client
        .exec(
            project,
            name,
            &LocalCommand {
                argv: &argv,
                uid: 0,
                gid: 0,
                cwd,
                stdin: None,
                max_output: 64 * 1024,
            },
            after(secs),
        )
        .map_err(|error| format!("{label}: {}", error.code))?;
    if done.code == 0 {
        Ok(done.stdout)
    } else {
        Err(format!("{label} exited with {}", done.code))
    }
}

/// [`exec`] in `session`'s folder with its environment.
pub fn exec_in(
    project: &str,
    name: &str,
    secs: u64,
    session: &Session<'_>,
    argv: &[&str],
) -> Result<String, String> {
    let label = argv.first().copied().unwrap_or("exec");
    let argv: Vec<String> = argv.iter().map(|a| (*a).to_owned()).collect();
    let done = node()?
        .exec_as(project, name, &argv, session, after(secs))
        .map_err(|f| {
            if f.code == "incus.operation_timeout" {
                format!("{label} did not finish within {secs}s")
            } else {
                format!("{label}: {}", incus_error(f))
            }
        })?;
    if done.code == 0 {
        return Ok(String::from_utf8_lossy(&done.stdout).into_owned());
    }
    Err(format!(
        "{label} exited with {}: {}",
        done.code,
        tail(&String::from_utf8_lossy(&done.stderr), 5)
    ))
}

/// `eth0` of the container as Incus expands it (its own, or else its profile's).
fn nic(
    socket: Option<&str>,
    project: &str,
    name: &str,
) -> Result<BTreeMap<String, String>, String> {
    let read = orbit_incus::instance_read(&InstanceQuery {
        devices: true,
        socket: Socket::from(socket),
        ..InstanceQuery::new(project, name, 30).map_err(incus_error)?
    })
    .map_err(incus_error)?;
    match read {
        InstanceRead::Present { devices, .. } => Ok(devices
            .and_then(|mut devices| devices.expanded_devices.remove("eth0"))
            .unwrap_or_default()),
        _ => Err(format!("container {name} not found")),
    }
}

/// Reserves `ip` on the container's `eth0` (Orbit pins each container's address on its NIC): the bridge then gives the
/// container that address on every boot, also after its lease ran out, so Caddy's upstream stays its own. Merges into
/// the NIC as Incus expands it, so its network and ACLs stay, whether `eth0` is the container's own or its profile's. A
/// running container takes it at once. Answers the other address when `eth0` already reserves one, and changes nothing
/// then.
pub fn pin_address(
    socket: Option<&str>,
    project: &str,
    name: &str,
    ip: &str,
) -> Result<Option<String>, String> {
    let eth0 = nic(socket, project, name)?;
    match eth0.get("ipv4.address").map(String::as_str) {
        Some(pinned) if pinned == ip => Ok(None),
        Some(other) => Ok(Some(other.to_owned())),
        None => {
            let order = DeviceRequest {
                project: project.into(),
                instance: name.into(),
                device: "eth0".into(),
                socket: socket.map(str::to_owned),
                merge: true,
                timeout_ms: 60_000,
                config: Some(BTreeMap::from([
                    ("type".into(), "nic".into()),
                    ("ipv4.address".into(), ip.into()),
                ])),
                ..DeviceRequest::default()
            };
            orbit_incus::device_ensure(&order).map_err(incus_error)?;
            Ok(None)
        }
    }
}

/// Drops the address the container's `eth0` reserves, keeping every other key: a container imported from another node
/// reserves an address of that node's bridge. Only the container's own `eth0` reserves one ([`pin_address`] makes it
/// its own), so it is written back as Incus expands it, without the address. A repeat changes nothing.
pub fn unpin_address(socket: Option<&str>, project: &str, name: &str) -> Result<(), String> {
    let mut config = nic(socket, project, name)?;
    if config.remove("ipv4.address").is_none() {
        return Ok(());
    }
    let order = DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: "eth0".into(),
        socket: socket.map(str::to_owned),
        timeout_ms: 60_000,
        config: Some(config),
        ..DeviceRequest::default()
    };
    orbit_incus::device_ensure(&order)
        .map(drop)
        .map_err(incus_error)
}

/// The container's IPv4 address on `eth0`, or `None` while it has none.
pub fn address(project: &str, name: &str) -> Result<Option<String>, String> {
    node()?
        .address(project, name, "eth0", after(30))
        .map_err(incus_error)
}

/// The bridge's own IPv4 address, without its prefix length.
pub fn bridge_address(bridge: &str) -> Result<Option<String>, String> {
    Ok(node()?
        .network_address(bridge, after(30))
        .map_err(incus_error)?
        .and_then(|cidr| cidr.split('/').next().map(str::to_owned)))
}

/// Stages a release's `.env` inside the container and replaces it atomically, with no host copy.
pub(super) fn publish_release_env(
    client: &Local,
    project: &str,
    name: &str,
    file: &str,
    content: &[u8],
) -> Result<(), String> {
    let failed = |reason| format!("env.write_failed: cannot publish the release .env ({reason})");
    let target = FilePath::new(project, name, file).map_err(|error| failed(error.code))?;
    let existing = client
        .stat_file(target, after(30))
        .map_err(|error| failed(error.code))?;
    if existing.is_some_and(|info| info.kind != FileKind::File) {
        return Err(failed("destination is not a regular file"));
    }

    // Incus applies the file's mode after transferring the contents. Keep the staging directory private.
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
    let owner = FileOwner {
        uid: super::AGENT_UID,
        gid: super::APP_GID,
        mode: 0o640,
    };
    client
        .make_dir(directory_path, private, after(30))
        .map_err(|error| failed(error.code))?;
    let result = (|| {
        client
            .put_file(staged_path, owner, content.len() as u64, content, after(30))
            .map_err(|error| failed(error.code))?;
        let info = client
            .stat_file(staged_path, after(30))
            .map_err(|error| failed(error.code))?;
        if info
            != Some(FileInfo {
                kind: FileKind::File,
                owner,
            })
        {
            return Err(failed("staged file has unexpected ownership or mode"));
        }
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
    })();
    if result.is_err() {
        let _ = client.delete_file(staged_path, after(30));
    }
    let _ = client.delete_file(directory_path, after(30));
    result
}

/// Writes `content` to `path` in the container with that numeric owner and mode, making missing parent folders (root,
/// `0755`) first. A file that already holds all three changes nothing.
pub fn push_file(
    project: &str,
    name: &str,
    path: &str,
    uid: u32,
    gid: u32,
    mode: &str,
    content: &[u8],
) -> Result<(), String> {
    push_file_changed(project, name, path, uid, gid, mode, content).map(drop)
}

/// As [`push_file`], answering whether the file or its metadata changed.
pub fn push_file_changed(
    project: &str,
    name: &str,
    path: &str,
    uid: u32,
    gid: u32,
    mode: &str,
    content: &[u8],
) -> Result<bool, String> {
    let at = json!({"instance": {"project": project, "name": name}});
    let mut system = orbit_host::NodeSystem::new();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    // The first folder below `/` is always there (`/etc`, `/var`, `/srv`, `/tmp`).
    for depth in 2..parts.len() {
        let folder = format!("/{}", parts[..depth].join("/"));
        orbit_host::file_ensure(
            &system,
            &json!({"state": "directory", "at": at, "path": folder,
                "owner": {"uid": 0, "gid": 0, "mode": "0755"}}),
        )
        .map_err(host_error)?;
    }
    let blob = system.blob(content.to_vec());
    orbit_host::file_ensure(
        &system,
        &json!({"state": "file", "at": at, "path": path, "content": blob,
            "owner": {"uid": uid, "gid": gid, "mode": mode}}),
    )
    .map(|changes| changes > 0)
    .map_err(host_error)
}

/// Copies the node's plain file `source` to `path` in the container with that numeric owner and mode.
pub fn push_node_file(
    project: &str,
    name: &str,
    source: &str,
    path: &str,
    owner: (u32, u32, &str),
) -> Result<(), String> {
    let (uid, gid, mode) = owner;
    orbit_host::file_ensure(
        &orbit_host::NodeSystem::new(),
        &json!({"state": "file", "at": {"instance": {"project": project, "name": name}}, "path": path,
            "content": {"node_file": source}, "owner": {"uid": uid, "gid": gid, "mode": mode}}),
    )
    .map(drop)
    .map_err(host_error)
}

/// Removes `path` in the container; a path that is not there changes nothing.
pub fn remove_file(project: &str, name: &str, path: &str) -> Result<(), String> {
    orbit_host::file_ensure(
        &orbit_host::NodeSystem::new(),
        &json!({"state": "absent", "at": {"instance": {"project": project, "name": name}}, "path": path}),
    )
    .map(drop)
    .map_err(host_error)
}

/// The systemd unit path masked inside every Instance container so services ordered after
/// `network-online.target` do not wait for DHCP DNS that `raw.dnsmasq=port=0` intentionally omits
/// (Orbit's `InstanceImage::WaitOnlineUnit` and `instance.prepare`).
pub const WAIT_ONLINE_UNIT_PATH: &str = "/etc/systemd/system/systemd-networkd-wait-online.service";

fn mask_wait_online_argv(project: &str, name: &str) -> [String; 10] {
    [
        "incus".to_owned(),
        "--project".to_owned(),
        project.to_owned(),
        "file".to_owned(),
        "create".to_owned(),
        "--create-dirs".to_owned(),
        "--type=symlink".to_owned(),
        "--force".to_owned(),
        format!("{name}{WAIT_ONLINE_UNIT_PATH}"),
        "/dev/null".to_owned(),
    ]
}

/// Masks `systemd-networkd-wait-online.service` inside `name` by linking it to `/dev/null`.
/// Works on both stopped and running containers (ported from Orbit's `instance.prepare` and
/// `instance-container-phase.yml`).
pub fn mask_wait_online(project: &str, name: &str) -> Result<(), String> {
    let argv = mask_wait_online_argv(project, name);
    let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
    command(30, &refs).map(drop)
}

/// Whether `systemd-networkd-wait-online.service` inside `name` is already masked to `/dev/null`.
fn is_wait_online_masked(project: &str, name: &str, running: bool) -> Result<bool, String> {
    if running {
        return Ok(exec(
            project,
            name,
            15,
            &["readlink", "--", WAIT_ONLINE_UNIT_PATH],
        )
        .ok()
        .is_some_and(|target| target.trim() == "/dev/null"));
    }
    let read = orbit_host::file_read(
        &orbit_host::NodeSystem::new(),
        &json!({
            "at": {"instance": {"project": project, "name": name}},
            "path": WAIT_ONLINE_UNIT_PATH,
        }),
    )
    .map_err(host_error)?;
    let doc = serde_json::to_value(read).map_err(|e| e.to_string())?;
    if doc["state"] != "present" || doc["type"] != "symlink" {
        return Ok(false);
    }
    let query =
        format!("/1.0/instances/{name}/files?project={project}&path={WAIT_ONLINE_UNIT_PATH}");
    Ok(command(15, &["incus", "query", "--raw", &query])
        .ok()
        .is_some_and(|target| target.trim() == "/dev/null"))
}

/// Ensures `systemd-networkd-wait-online.service` inside `name` is masked to `/dev/null`.
/// Answers whether the mask was written.
pub fn ensure_wait_online_masked(project: &str, name: &str, running: bool) -> Result<bool, String> {
    if is_wait_online_masked(project, name, running)? {
        return Ok(false);
    }
    mask_wait_online(project, name)?;
    Ok(true)
}

/// A plain file of the container: its numeric owner, group and mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
    pub mode: String,
}

/// The bytes and owner of a plain file in the container, `None` when nothing is at the path. A folder or a link fails.
pub fn pull_file(
    project: &str,
    name: &str,
    path: &str,
) -> Result<Option<(Vec<u8>, Owner)>, String> {
    let mut bytes = Vec::new();
    let path = orbit_incus::FilePath::new(project, name, path).map_err(incus_error)?;
    let owner = orbit_incus::Local::default()
        .get_file(path, &mut bytes, after(30))
        .map_err(incus_error)?;
    Ok(owner.map(|owner| {
        (
            bytes,
            Owner {
                uid: owner.uid,
                gid: owner.gid,
                mode: format!("{:04o}", owner.mode),
            },
        )
    }))
}

/// Converges the container with `orbit_incus::instance_ensure` (`state`, and any of `source`, `unshift`, `force`).
pub fn ensure(project: &str, name: &str, secs: u64, state: InstanceState) -> Result<u32, String> {
    orbit_incus::instance_ensure(
        &InstanceRequest::new(project, name, secs, state).map_err(incus_error)?,
    )
    .map_err(incus_error)
}

/// Redacts `text` with [`orbit_redact::redact_credentials`], then keeps its last `lines` non-empty
/// lines joined with ` | `, at most 1,000 characters.
pub fn tail(text: &str, lines: usize) -> String {
    orbit_redact::redact_tail(text, lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn file_request(listener: &UnixListener) -> (UnixStream, String, Vec<u8>) {
        let (mut stream, _) = listener.accept().expect("Incus request");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let mut reader = BufReader::new(&mut stream);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).expect("request header"), 0);
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let length = head
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map_or(0, |(_, value)| {
                value.trim().parse().expect("content length")
            });
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("request body");
        (stream, head, body)
    }

    fn file_response(mut stream: UnixStream, status: &str, headers: &str, body: &str) {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{headers}\r\n{body}",
            body.len()
        )
        .expect("Incus response");
    }

    #[test]
    fn release_env_is_staged_with_checked_metadata_before_atomic_rename() {
        const FILE: &str = "/srv/workspace/.env";
        const CONTENT: &str = "API_SECRET=fixture-only\n";
        const FILE_API: &str =
            "/1.0/instances/instance-7-abcdefabcdef/files?project=releases&path=";
        const ENCODED_FILE: &str = "%2Fsrv%2Fworkspace%2F.env";
        const FILE_META: &str =
            "X-Incus-type: file\r\nX-Incus-uid: 2750\r\nX-Incus-gid: 33\r\nX-Incus-mode: 0640\r\n";

        let dir = tempfile::tempdir().expect("scratch socket directory");
        let socket = dir.path().join("incus.sock");
        let listener = UnixListener::bind(&socket).expect("Incus socket");
        let server =
            std::thread::spawn(move || {
                let (stream, head, body) = file_request(&listener);
                assert!(head.starts_with(&format!("HEAD {FILE_API}{ENCODED_FILE} ")));
                assert!(body.is_empty());
                file_response(stream, "200 OK", FILE_META, "");

                let (stream, head, body) = file_request(&listener);
                assert!(head.starts_with(&format!("POST {FILE_API}{ENCODED_FILE}.orbit-new-")));
                let staged_dir = head
                    .split_once("&path=")
                    .unwrap()
                    .1
                    .split_whitespace()
                    .next()
                    .unwrap();
                assert!(head.contains("X-Incus-type: directory\r\n"));
                assert!(head.contains("X-Incus-mode: 0700\r\n"));
                assert!(body.is_empty());
                file_response(stream, "200 OK", "", "");

                let encoded_staged = format!("{staged_dir}%2Fcontent");
                let (stream, head, body) = file_request(&listener);
                assert!(head.starts_with(&format!("POST {FILE_API}{encoded_staged} ")));
                assert!(head.contains(FILE_META));
                assert_eq!(body, CONTENT.as_bytes());
                file_response(stream, "200 OK", "", "");

                let (stream, head, body) = file_request(&listener);
                assert!(head.starts_with(&format!("HEAD {FILE_API}{encoded_staged} ")));
                assert!(body.is_empty());
                file_response(stream, "200 OK", FILE_META, "");

                let staged = format!(
                    "{FILE}.orbit-new-{}/content",
                    staged_dir.split_once(".orbit-new-").unwrap().1
                );
                let (stream, head, body) = file_request(&listener);
                assert!(head.starts_with(
                    "POST /1.0/instances/instance-7-abcdefabcdef/exec?project=releases "
                ));
                let exec: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    exec["command"],
                    json!(["mv", "-f", "-T", "--", staged, FILE])
                );
                assert_eq!(exec["record-output"], false);
                assert!(exec["environment"].as_object().unwrap().is_empty());
                // Refusing the rename leaves the original alone and lets us verify cleanup.
                file_response(
                    stream,
                    "500 Error",
                    "",
                    &json!({"type": "error", "error": CONTENT}).to_string(),
                );

                for path in [&encoded_staged, staged_dir] {
                    let (stream, head, body) = file_request(&listener);
                    assert!(head.starts_with(&format!("DELETE {FILE_API}{path} ")));
                    assert!(body.is_empty());
                    file_response(stream, "200 OK", "", "");
                }
            });
        let client = Local::at(socket.to_str().unwrap());
        let result = publish_release_env(
            &client,
            "releases",
            "instance-7-abcdefabcdef",
            FILE,
            CONTENT.as_bytes(),
        );
        let error = result.expect_err("the Incus fixture refused the rename");
        assert_eq!(error, "env.write_failed: mv: incus.api_failed");
        server
            .join()
            .expect("publication only used the typed file and exec endpoints");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail("a\n\nb\nc\n", 2), "b | c");
        assert_eq!(tail(&"x".repeat(2000), 1).chars().count(), 1001);
        let pem = "-----BEGIN PRIVATE KEY-----\nL1\nL2\nL3\nL4\nL5\nL6\n-----END PRIVATE KEY-----\n\x1b[31mghp_0123456789abcdefghijABCDEFGHIJ\x1b[0m failed";
        let got = tail(pem, 5);
        assert!(!got.contains("L6"), "{got}");
        assert!(!got.contains("ghp_"), "{got}");
        assert_eq!(got, "[REDACTED] | [REDACTED] failed");
        assert_eq!(
            tail(
                "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\nafter",
                5
            ),
            "after"
        );
    }

    #[test]
    fn errors_carry_the_code_and_detail() {
        let failure = InstanceQuery::new("p", "../x", 1).expect_err("a bad name");
        assert!(incus_error(failure).starts_with("incus.input_invalid: "));
    }

    #[test]
    fn mask_wait_online_argv_creates_forced_dev_null_symlink() {
        let argv = mask_wait_online_argv("orbit-omega-instances", "instance-7");
        assert_eq!(
            argv,
            [
                "incus",
                "--project",
                "orbit-omega-instances",
                "file",
                "create",
                "--create-dirs",
                "--type=symlink",
                "--force",
                "instance-7/etc/systemd/system/systemd-networkd-wait-online.service",
                "/dev/null",
            ]
        );
    }
}
