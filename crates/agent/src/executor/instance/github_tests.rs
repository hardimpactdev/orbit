use std::{
    io::{BufRead as _, BufReader, Read as _, Seek as _, Write as _},
    os::unix::net::UnixListener,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use orbit_incus::fake::Fake;
use serde_json::json;
use tokio::process::Command;

use super::*;
use crate::github_credentials::{Credential, serve_connection};

const PREFIX: &str = "orbit-test";
const PROJECT: &str = "orbit-test-instances";
const INSTANCE: &str = "instance-42";
const INSTANCE_API: &str = "/1.0/instances/instance-42?project=orbit-test-instances";
const STATE_API: &str = "/1.0/instances/instance-42/state?project=orbit-test-instances";
const GIT_SCRIPT: &str = "%2Fusr%2Flocal%2Flibexec%2Forbit-test-git-credential";
const GH_SCRIPT: &str = "%2Fusr%2Flocal%2Fbin%2Fgh";
const OLD_TOKEN: &str = "%2Fvar%2Flib%2Forbit-test%2Fgithub%2Ftoken";
const EXEC_API: &str = "/1.0/instances/instance-42/exec?project=orbit-test-instances";
const EXEC_LOGS: &str = "/1.0/instances/instance-42/logs/exec-output/exec_abcd";
const OLD_PROFILE: &str = "%2Fetc%2Fprofile.d%2F90-orbit-test-github.sh";

#[derive(Default)]
struct GuestState {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    frozen: AtomicBool,
}

fn guest_api(socket: &Path) -> Arc<GuestState> {
    let guest = Arc::new(GuestState::default());
    guest.files.lock().unwrap().extend([
        (OLD_TOKEN.to_owned(), b"ghs_retired".to_vec()),
        (
            OLD_PROFILE.to_owned(),
            b"export GH_TOKEN=ghs_retired".to_vec(),
        ),
    ]);
    let listener = UnixListener::bind(socket).unwrap();
    let sandbox = socket.parent().unwrap().to_path_buf();
    let state = Arc::clone(&guest);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let stream = stream.unwrap();
            let mut reader = BufReader::new(stream);
            let mut first = String::new();
            if reader.read_line(&mut first).unwrap() == 0 {
                break;
            }
            let mut length = 0;
            let mut mode = String::new();
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                if header == "\r\n" {
                    break;
                }
                let header = header.to_ascii_lowercase();
                if let Some(value) = header.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                if let Some(value) = header.strip_prefix("x-incus-mode:") {
                    mode = value.trim().to_owned();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let mut line = first.split_whitespace();
            let method = line.next().unwrap();
            let target = line.next().unwrap();
            let (status, headers, response) = if target == STATE_API && method == "PUT" {
                let order: serde_json::Value = serde_json::from_slice(&body).unwrap();
                match order["action"].as_str() {
                    Some("freeze") => state.frozen.store(true, Ordering::SeqCst),
                    Some("unfreeze") => state.frozen.store(false, Ordering::SeqCst),
                    _ => panic!("unexpected power action"),
                }
                ("200 OK", "", r#"{"type":"sync","metadata":{}}"#)
            } else if let Some(response) = exec_reply(&sandbox, target, method, &body) {
                ("200 OK", "", response)
            } else {
                let path = target.split_once("&path=").unwrap().1;
                let mut files = state.files.lock().unwrap();
                match method {
                    "HEAD"
                        if matches!(path, "%2Fusr%2Flocal%2Flibexec" | "%2Fusr%2Flocal%2Fbin") =>
                    {
                        (
                            "200 OK",
                            "X-Incus-type: directory\r\nX-Incus-mode: 0755\r\nX-Incus-uid: 0\r\nX-Incus-gid: 0\r\n",
                            "",
                        )
                    }
                    "DELETE" if files.remove(path).is_some() => ("200 OK", "", ""),
                    "DELETE" => ("404 Not Found", "", ""),
                    "POST" => {
                        assert_eq!(mode, "0755", "the helper must be executable");
                        files.insert(path.to_owned(), body);
                        ("200 OK", "", "")
                    }
                    _ => panic!("unexpected typed Incus file request: {first}"),
                }
            };
            write!(
                reader.get_mut(),
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len(),
            )
            .unwrap();
        }
    });
    guest
}

fn exec_reply(worktree: &Path, target: &str, method: &str, body: &[u8]) -> Option<&'static str> {
    if target == EXEC_API && method == "POST" {
        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(req["cwd"], WORKSPACE);
        assert_eq!(req["user"], AGENT_UID);
        assert_eq!(req["group"], AGENT_UID);
        let mut args = req["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap());
        assert_eq!(args.next(), Some("/usr/bin/git"));
        git(worktree, &args.collect::<Vec<_>>());
        return Some(r#"{"type":"async","operation":"/1.0/operations/abcd"}"#);
    }
    if method == "GET" && target.starts_with("/1.0/operations/abcd/wait?") {
        return Some(concat!(
            r#"{"type":"sync","metadata":{"status_code":200,"metadata":{"return":0,"output":{"1":"#,
            r#""/1.0/instances/instance-42/logs/exec-output/exec_abcd.stdout","2":"#,
            r#""/1.0/instances/instance-42/logs/exec-output/exec_abcd.stderr"}}}}"#,
        ));
    }
    if target.starts_with(EXEC_LOGS) {
        return match method {
            "GET" => Some(""),
            "DELETE" => Some(r#"{"type":"sync","metadata":{}}"#),
            _ => None,
        };
    }
    None
}

fn git(worktree: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(worktree)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {:?}", output.stderr);
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

async fn git_credential(script: &str, operation: &str, path: &str) -> Vec<u8> {
    // Store and erase can exit before reading stdin. Prepare the request before spawning.
    let mut input = tempfile::tempfile().unwrap();
    write!(input, "protocol=https\nhost=github.com\npath={path}\n\n").unwrap();
    input.rewind().unwrap();
    let output = Command::new("/bin/sh")
        .args(["-c", script, "git-credential", operation])
        .stdin(Stdio::from(input))
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "git credential {operation}: {output:?}"
    );
    output.stdout
}

#[tokio::test]
async fn the_installed_helpers_request_on_demand_across_freeze_and_wake() {
    let tmp = tempfile::tempdir().unwrap();
    let incus_socket = tmp.path().join("incus.sock");
    let guest = guest_api(&incus_socket);
    let local = Local::at(incus_socket.to_str().unwrap());
    remove_pushed_credentials(&local, PREFIX, PROJECT, INSTANCE).unwrap();
    write_helpers(&local, PREFIX, PROJECT, INSTANCE).unwrap();

    let network = tmp.path().join("credentials.sock");
    let listener = tokio::net::UnixListener::bind(&network).unwrap();
    let calls = Arc::new(AtomicU32::new(0));
    let task = {
        let calls = Arc::clone(&calls);
        let guest = Arc::clone(&guest);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                assert!(
                    !guest.frozen.load(Ordering::SeqCst),
                    "a frozen guest cannot run a helper"
                );
                let calls = &calls;
                serve_connection(stream, 42, |request| async move {
                    assert_eq!(request.instance_id, 42);
                    let number = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    match request.repository_path.as_deref() {
                        None | Some("a/shop.git") => Credential::Token(format!("ghs_{number}")),
                        Some(_) => Credential::Denied,
                    }
                })
                .await;
            }
        })
    };
    // Run the installed bodies with their declared interpreter. A parallel fork can
    // inherit an open writer for a newly created script and make direct exec fail.
    let script = |file: &str| {
        let content = String::from_utf8(guest.files.lock().unwrap()[file].clone()).unwrap();
        assert!(content.starts_with("#!/bin/sh\n"));
        content.replace(
            &format!("{GUEST_DIRECTORY}/{SOCKET_NAME}"),
            network.to_str().unwrap(),
        )
    };
    let git = script(GIT_SCRIPT);
    let gh = script(GH_SCRIPT).replace(
        "/usr/bin/gh",
        r#"/bin/sh -c 'printf "%s\n" "$GH_TOKEN" "$@"' gh"#,
    );
    assert_eq!(
        git_credential(&git, "get", "a/shop.git").await,
        b"username=x-access-token\npassword=ghs_1\n\n"
    );
    let run_gh = Command::new("/bin/sh")
        .args(["-c", &gh, "gh", "pr", "view", "a b"])
        .env("GH_TOKEN", "stale")
        .output()
        .await
        .unwrap();
    assert!(run_gh.status.success());
    assert_eq!(run_gh.stdout, b"ghs_2\npr\nview\na b\n");
    for action in ["store", "erase"] {
        assert!(git_credential(&git, action, "a/shop.git").await.is_empty());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    for (action, frozen) in [("freeze", true), ("unfreeze", false)] {
        local
            .change(
                "PUT",
                STATE_API,
                Some(&json!({"action": action})),
                None,
                Instant::now() + WAIT,
            )
            .unwrap();
        assert_eq!(guest.frozen.load(Ordering::SeqCst), frozen);
    }
    assert_eq!(
        git_credential(&git, "get", "a/shop.git").await,
        b"username=x-access-token\npassword=ghs_3\n\n"
    );
    assert!(git_credential(&git, "get", "a/other.git").await.is_empty());
    assert_eq!(
        calls.load(Ordering::SeqCst),
        4,
        "the denied path reached the agent"
    );
    let files = guest.files.lock().unwrap();
    assert_eq!(
        files.keys().map(String::as_str).collect::<Vec<_>>(),
        [GH_SCRIPT, GIT_SCRIPT]
    );
    assert!(
        files
            .values()
            .all(|body| !body.windows(4).any(|window| window == b"ghs_"))
    );
    task.abort();
    // Wake the fake Incus listener so the fixture thread can exit.
    drop(std::os::unix::net::UnixStream::connect(&incus_socket).unwrap());
}

#[test]
fn existing_stopped_containers_lose_the_old_credentials_without_exec() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("incus.sock");
    let guest = guest_api(&socket);
    let local = Local::at(socket.to_str().unwrap());
    let migrate = || {
        migrate_clients(&local, PREFIX, PROJECT, INSTANCE, false, || {
            panic!("a stopped Instance cannot run commands");
        })
    };
    assert!(migrate().unwrap());
    assert!(guest.files.lock().unwrap().is_empty());
    assert!(!migrate().unwrap());
    drop(std::os::unix::net::UnixStream::connect(&socket).unwrap());
}

#[test]
fn the_typed_incus_device_mounts_only_the_socket_directory_read_only() {
    let incus = Fake::new();
    incus.insert(INSTANCE_API, json!({"devices": {"eth0": {"type": "nic"}}}));
    mount(PREFIX, PROJECT, INSTANCE, Some(incus.socket())).unwrap();
    mount(PREFIX, PROJECT, INSTANCE, Some(incus.socket())).unwrap();
    let container = incus.doc(INSTANCE_API).unwrap();
    assert_eq!(
        container["devices"]["orbit-github"],
        json!({"type": "disk", "path": "/opt/orbit-github-credentials", "source": "/var/lib/orbit-test-github",
            "readonly": "true", "shift": "false", "required": "false"})
    );
    assert_eq!(container["devices"]["eth0"]["type"], "nic");
    assert_eq!(
        incus
            .calls()
            .iter()
            .filter(|call| call.method == "PUT")
            .count(),
        1
    );
}

#[test]
fn restricting_a_clone_marks_it_restricted_and_removes_the_github_socket_device() {
    let incus = Fake::new();
    incus.insert(
        INSTANCE_API,
        json!({
            "name": INSTANCE,
            "config": {},
            "devices": {
                "eth0": {"type": "nic"},
                "orbit-github": {
                    "type": "disk",
                    "path": "/opt/orbit-github-credentials",
                    "source": "/var/lib/orbit-test-github",
                    "readonly": "true",
                    "shift": "false",
                    "required": "false"
                }
            }
        }),
    );
    restrict_at(PROJECT, INSTANCE, Some(incus.socket())).unwrap();
    restrict_at(PROJECT, INSTANCE, Some(incus.socket())).unwrap();
    let container = incus.doc(INSTANCE_API).unwrap();
    assert_eq!(container["config"][RESTRICTED], "true");
    assert!(container["devices"].get(DEVICE_NAME).is_none());
    assert_eq!(container["devices"]["eth0"]["type"], "nic");
    assert_eq!(
        incus
            .calls()
            .iter()
            .filter(|call| call.method == "PATCH")
            .count(),
        1
    );
    assert_eq!(
        incus
            .calls()
            .iter()
            .filter(|call| call.method == "PUT")
            .count(),
        1
    );
}

#[test]
fn origin_is_set_for_both_fetch_and_push_and_repaired_on_repeat() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("incus.sock");
    let _api = guest_api(&socket);
    let guest = Guest {
        project: PROJECT,
        name: INSTANCE,
        incus: Inner::node(socket.to_str()).unwrap(),
    };
    let git = |args: &[&str]| git(tmp.path(), args);
    git(&["init", "--quiet"]);
    git(&["remote", "add", "origin", "https://github.com/a/copy.git"]);
    git(&[
        "remote",
        "set-url",
        "--push",
        "origin",
        "https://github.com/a/other.git",
    ]);
    for url in [
        "https://github.com/a/shop.git",
        "https://github.com/a/moved.git",
    ] {
        guest.configure_origin(url).unwrap();
        assert_eq!(git(&["remote", "get-url", "origin"]), url);
        assert_eq!(git(&["remote", "get-url", "--push", "origin"]), url);
        assert_eq!(
            git(&["config", "--get-all", "remote.origin.fetch"]),
            "+refs/heads/*:refs/remotes/origin/*"
        );
    }
    drop(std::os::unix::net::UnixStream::connect(&socket).unwrap());
}
