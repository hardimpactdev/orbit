use std::{
    io::{BufRead as _, BufReader, Read as _, Seek as _, Write as _},
    os::unix::net::UnixListener,
    path::Path,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering},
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
const OLD_TOKEN: &str = "%2Fvar%2Flib%2Forbit-test%2Fgithub%2Ftoken";
const EXEC_API: &str = "/1.0/instances/instance-42/exec?project=orbit-test-instances";
const EXEC_LOGS: &str = "/1.0/instances/instance-42/logs/exec-output/exec_abcd";
const OLD_PROFILE: &str = "%2Fetc%2Fprofile.d%2F90-orbit-test-github.sh";

#[derive(Default)]
struct GuestState {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    frozen: AtomicBool,
    baked: AtomicBool,
    packages: Mutex<Vec<Vec<String>>>,
    stdout: Mutex<String>,
    /// The exit code of the last command the fake ran.
    code: AtomicI64,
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
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let mut line = first.split_whitespace();
            let method = line.next().unwrap();
            let target = line.next().unwrap();
            let response_body: String;
            let (status, headers, response) = if target == STATE_API && method == "PUT" {
                let order: serde_json::Value = serde_json::from_slice(&body).unwrap();
                match order["action"].as_str() {
                    Some("freeze") => state.frozen.store(true, Ordering::SeqCst),
                    Some("unfreeze") => state.frozen.store(false, Ordering::SeqCst),
                    _ => panic!("unexpected power action"),
                }
                ("200 OK", "", r#"{"type":"sync","metadata":{}}"#)
            } else if let Some(response) = exec_reply(&state, &sandbox, target, method, &body) {
                response_body = response;
                ("200 OK", "", response_body.as_str())
            } else {
                let path = target.split_once("&path=").unwrap().1;
                let mut files = state.files.lock().unwrap();
                match method {
                    "DELETE" if files.remove(path).is_some() => ("200 OK", "", ""),
                    "DELETE" => ("404 Not Found", "", ""),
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

/// Runs a Git command the guest was asked to run: in the work tree as `agent`, or as root on the system configuration
/// file [`SYSTEM_CONFIG`] in the sandbox.
fn exec_reply(
    state: &GuestState,
    sandbox: &Path,
    target: &str,
    method: &str,
    body: &[u8],
) -> Option<String> {
    if target == EXEC_API && method == "POST" {
        let req: serde_json::Value = serde_json::from_slice(body).unwrap();
        let mut args = req["command"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap());
        let command = args.next().unwrap();
        if matches!(command, "/usr/bin/dpkg-query" | "/usr/bin/apt-get") {
            let argv = serde_json::from_value(req["command"].clone()).unwrap();
            state.packages.lock().unwrap().push(argv);
            let query = command == "/usr/bin/dpkg-query";
            let baked = state.baked.load(Ordering::SeqCst);
            state
                .code
                .store(i64::from(query && !baked), Ordering::SeqCst);
            *state.stdout.lock().unwrap() = match (query, baked) {
                (true, true) => "installed\ninstalled\n",
                (true, false) => "installed\n",
                _ => "",
            }
            .into();
            return Some(r#"{"type":"async","operation":"/1.0/operations/abcd"}"#.to_owned());
        }
        assert_eq!(command, "/usr/bin/git");
        let args = args.collect::<Vec<_>>();
        let code = if req.get("cwd").is_some() {
            assert_eq!(req["cwd"], WORKSPACE);
            assert_eq!(req["user"], AGENT_UID);
            assert_eq!(req["group"], AGENT_UID);
            git(sandbox, &args);
            0
        } else {
            assert!(req.get("user").is_none(), "root runs the system config");
            assert_eq!(args[..2], ["config", "--system"]);
            system_git(sandbox, &args).0
        };
        state.code.store(code, Ordering::SeqCst);
        return Some(r#"{"type":"async","operation":"/1.0/operations/abcd"}"#.to_owned());
    }
    if method == "GET" && target.starts_with("/1.0/operations/abcd/wait?") {
        let code = state.code.load(Ordering::SeqCst);
        return Some(format!(
            concat!(
                r#"{{"type":"sync","metadata":{{"status_code":200,"metadata":{{"return":{},"output":{{"1":"#,
                r#""/1.0/instances/instance-42/logs/exec-output/exec_abcd.stdout","2":"#,
                r#""/1.0/instances/instance-42/logs/exec-output/exec_abcd.stderr"}}}}}}}}"#,
            ),
            code
        ));
    }
    if target.starts_with(EXEC_LOGS) {
        return match method {
            "GET" if target.contains(".stdout?") => {
                Some(std::mem::take(&mut *state.stdout.lock().unwrap()))
            }
            "GET" => Some(String::new()),
            "DELETE" => Some(r#"{"type":"sync","metadata":{}}"#.to_owned()),
            _ => None,
        };
    }
    None
}

/// The sandbox file that stands in for the guest's `/etc/gitconfig`.
const SYSTEM_CONFIG: &str = "system.gitconfig";

/// Runs `git` in `sandbox` with [`SYSTEM_CONFIG`] as its system configuration and no global one; answers the exit code
/// and standard output.
fn system_git(sandbox: &Path, args: &[&str]) -> (i64, String) {
    let output = std::process::Command::new("git")
        .current_dir(sandbox)
        .env("GIT_CONFIG_SYSTEM", sandbox.join(SYSTEM_CONFIG))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.code().unwrap().into(),
        String::from_utf8(output.stdout).unwrap().trim().to_owned(),
    )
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
    assert!(guest.files.lock().unwrap().is_empty());
    let installed = running_guest();
    write_helpers(&Local::at(&installed.socket()), PREFIX, PROJECT, INSTANCE).unwrap();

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
        let (_, content) = installed.guest_file(&file_url(file)).unwrap();
        let content = String::from_utf8(content).unwrap();
        assert!(content.starts_with("#!/bin/sh\n"));
        content.replace(
            &format!("{GUEST_DIRECTORY}/{SOCKET_NAME}"),
            network.to_str().unwrap(),
        )
    };
    let git = script(&git_helper());
    let gh = script(GH_WRAPPER).replace(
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
    // Exactly the two helpers remain beside their folders: no staged copy, and no token in either.
    let mut held = installed.guest_file_urls();
    held.sort();
    let mut expected = [
        "/usr/local/bin",
        "/usr/local/libexec",
        &git_helper(),
        GH_WRAPPER,
    ]
    .map(file_url);
    expected.sort();
    assert_eq!(held, expected);
    for file in [git_helper(), GH_WRAPPER.to_owned()] {
        let (owner, body) = installed.guest_file(&file_url(&file)).unwrap();
        assert_eq!(owner, (0, 0, 0o755), "{file} is root's and executable");
        assert!(!body.windows(4).any(|window| window == b"ghs_"));
    }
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
fn either_mark_makes_a_container_a_restricted_clone() {
    let restricted = |config: &[(&str, &str)]| {
        restricted_config(|key| config.iter().find(|(k, _)| *k == key).map(|(_, v)| *v))
    };
    assert!(restricted(&[("user.orbit.restricted", "true")]));
    assert!(restricted(&[("user.orbit.restricted_guest", "true")]));
    assert!(!restricted(&[("user.orbit.restricted", "false")]));
    assert!(!restricted(&[]));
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
    assert_eq!(
        container["config"],
        json!({"user.orbit.restricted_guest": "true", "user.orbit.restricted": "true"})
    );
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
fn baked_github_clients_skip_apt_and_old_images_still_install_them() {
    for baked in [true, false] {
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("incus.sock");
        let api = guest_api(&socket);
        api.baked.store(baked, Ordering::SeqCst);
        Guest {
            project: PROJECT,
            name: INSTANCE,
            incus: Inner::node(socket.to_str()).unwrap(),
        }
        .ensure_client_packages()
        .unwrap();
        let commands = api.packages.lock().unwrap();
        assert_eq!(
            commands[0],
            [
                "/usr/bin/dpkg-query",
                "-W",
                "-f=${db:Status-Status}\\n",
                "curl",
                "gh"
            ]
        );
        if baked {
            assert_eq!(commands.len(), 1);
        } else {
            assert_eq!(commands.len(), 3);
            assert_eq!(commands[1], ["/usr/bin/apt-get", "-q", "update"]);
            assert_eq!(
                commands[2],
                [
                    "/usr/bin/apt-get",
                    "-qy",
                    "install",
                    "--no-install-recommends",
                    "--no-remove",
                    "curl",
                    "gh"
                ]
            );
        }
    }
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

fn sandbox_guest(socket: &Path) -> Guest<'static> {
    Guest {
        project: PROJECT,
        name: INSTANCE,
        incus: Inner::node(socket.to_str()).unwrap(),
    }
}

#[test]
fn a_restricted_clone_loses_only_the_dead_credential_helper() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("incus.sock");
    let _api = guest_api(&socket);
    let system = |args: &[&str]| system_git(tmp.path(), args);
    // The seed's system configuration, as `install_clients` and the image left it.
    for (key, value) in [
        ("safe.directory", WORKSPACE),
        (GIT_HELPER, ""),
        (GIT_HELPER, "/usr/local/libexec/orbit-test-git-credential"),
        (GIT_HELPER_PATHS, "true"),
    ] {
        assert_eq!(system(&["config", "--system", "--add", key, value]).0, 0);
    }
    let guest = sandbox_guest(&socket);
    // Twice: the second run finds nothing left to remove.
    for _ in 0..2 {
        guest.remove_credential_helper().unwrap();
    }

    assert_eq!(
        system(&["config", "--system", "--get-all", GIT_HELPER]).0,
        1
    );
    assert_eq!(
        system(&["config", "--system", "--get-all", GIT_HELPER_PATHS]).0,
        1
    );
    assert_eq!(
        system(&["config", "--system", "--get", "safe.directory"]),
        (0, WORKSPACE.to_owned())
    );
    drop(std::os::unix::net::UnixStream::connect(&socket).unwrap());
}

/// The typed file URL of `path` in the test Instance.
fn file_url(path: &str) -> String {
    format!(
        "/1.0/instances/{INSTANCE}/files?project={PROJECT}&path={}",
        path.replace('/', "%2F")
    )
}

/// The Git credential helper's guest path for [`PREFIX`].
fn git_helper() -> String {
    format!("/usr/local/libexec/{PREFIX}-git-credential")
}

/// A fake Incus whose test Instance runs, with `/usr/local/bin` in place and `publish_file`'s rename answered.
fn running_guest() -> Fake {
    let incus = Fake::new();
    incus.insert(INSTANCE_API, json!({"name": INSTANCE, "status": "Running"}));
    // `publish_file`'s rename; the fake moves the staged file itself.
    incus.on_exec(|_, argv| {
        assert_eq!(argv[..4], ["mv", "-f", "-T", "--"]);
        orbit_incus::fake::ExecReply::default()
    });
    Local::at(&incus.socket())
        .make_dir(
            FilePath::new(PROJECT, INSTANCE, "/usr/local/bin").unwrap(),
            FileOwner {
                uid: 0,
                gid: 0,
                mode: 0o755,
            },
            Instant::now() + WAIT,
        )
        .unwrap();
    incus
}

#[test]
fn the_unrestricted_helpers_are_published_root_owned_and_never_written_through_a_link() {
    let incus = running_guest();
    let local = Local::at(&incus.socket());
    // The seed's helper and wrapper, with an owner and mode an in-place overwrite would keep.
    for file in [git_helper(), GH_WRAPPER.to_owned()] {
        incus.put_guest_file(&file_url(&file), (1000, 1000, 0o700), b"seed body");
    }
    assert_eq!(
        write_helpers(&local, PREFIX, PROJECT, INSTANCE).unwrap(),
        git_helper()
    );
    for (file, body) in [
        (git_helper(), helper()),
        (GH_WRAPPER.to_owned(), gh_wrapper()),
    ] {
        assert_eq!(
            incus.guest_file(&file_url(&file)),
            Some(((0, 0, 0o755), body.into_bytes())),
            "{file} is replaced, root's and executable"
        );
        let staged = format!("{}.orbit-new-", file.replace('/', "%2F"));
        assert!(
            incus
                .calls()
                .iter()
                .any(|call| call.method == "POST" && call.target.contains(&staged)),
            "{file} is staged beside its path and renamed into place"
        );
    }
    let (owner, _) = incus.guest_file(&file_url("/usr/local/libexec")).unwrap();
    assert_eq!(owner, (0, 0, 0o755), "the missing folder is made root's");

    // A seed with both exact files needs no staging or replacement.
    let before = incus.calls().len();
    write_helpers(&local, PREFIX, PROJECT, INSTANCE).unwrap();
    assert!(
        incus.calls()[before..]
            .iter()
            .all(|call| call.method == "GET" || call.method == "HEAD")
    );

    // A link at either path is refused, and what it points at is not written.
    for file in [git_helper(), GH_WRAPPER.to_owned()] {
        let incus = running_guest();
        let local = Local::at(&incus.socket());
        let path = FilePath::new(PROJECT, INSTANCE, &file).unwrap();
        local
            .make_symlink(path, "/etc/shadow", Instant::now() + WAIT)
            .unwrap();
        assert!(write_helpers(&local, PREFIX, PROJECT, INSTANCE).is_err());
        assert_eq!(
            local
                .read_symlink(path, Instant::now() + WAIT)
                .unwrap()
                .as_deref(),
            Some("/etc/shadow")
        );
        assert!(incus.guest_file(&file_url("/etc/shadow")).is_none());
    }
}

#[test]
fn a_stopped_instance_gets_fresh_root_owned_helpers_without_exec() {
    let incus = Fake::new();
    incus.insert(INSTANCE_API, json!({"name": INSTANCE, "status": "Stopped"}));
    incus.on_exec(|_, argv| panic!("a stopped Instance runs no command: {argv:?}"));
    incus.put_guest_file(&file_url(GH_WRAPPER), (1000, 1000, 0o700), b"seed body");
    let local = Local::at(&incus.socket());
    write_helpers(&local, PREFIX, PROJECT, INSTANCE).unwrap();
    for (file, body) in [
        (git_helper(), helper()),
        (GH_WRAPPER.to_owned(), gh_wrapper()),
    ] {
        assert_eq!(
            incus.guest_file(&file_url(&file)),
            Some(((0, 0, 0o755), body.into_bytes())),
        );
    }
}

#[test]
fn a_restricted_clone_publishes_a_clear_gh_refusal_and_never_writes_through_a_link() {
    let incus = running_guest();
    let local = Local::at(&incus.socket());
    // The seed's wrapper, with an owner and mode an in-place overwrite would keep.
    incus.put_guest_file(&file_url(GH_WRAPPER), (1000, 1000, 0o700), b"old wrapper");
    refuse_gh(&local, PROJECT, INSTANCE).unwrap();

    let (owner, body) = incus.guest_file(&file_url(GH_WRAPPER)).unwrap();
    assert_eq!(owner, (0, 0, 0o755));
    assert_eq!(body, gh_disabled().as_bytes());
    assert!(
        incus.calls().iter().any(|call| call.method == "POST"
            && call.target.contains("%2Fusr%2Flocal%2Fbin%2Fgh.orbit-new-")),
        "the stub is staged beside the wrapper and renamed into place"
    );
    let gh = String::from_utf8(body).unwrap();
    assert!(gh.starts_with("#!/bin/sh\n"));
    assert!(!gh.contains(SOCKET_NAME), "the stub asks no socket");
    let run = std::process::Command::new("/bin/sh")
        .args(["-c", &gh, "gh", "--version"])
        .output()
        .unwrap();
    assert_eq!(run.status.code(), Some(1));
    assert!(run.stdout.is_empty());
    assert_eq!(
        String::from_utf8(run.stderr).unwrap(),
        format!("{GH_DISABLED}\n")
    );

    // A link at the wrapper's path is refused, and what it points at is not written.
    let path = FilePath::new(PROJECT, INSTANCE, GH_WRAPPER).unwrap();
    local.delete_file(path, Instant::now() + WAIT).unwrap();
    local
        .make_symlink(path, "/etc/shadow", Instant::now() + WAIT)
        .unwrap();
    assert!(refuse_gh(&local, PROJECT, INSTANCE).is_err());
    assert_eq!(
        local
            .read_symlink(path, Instant::now() + WAIT)
            .unwrap()
            .as_deref(),
        Some("/etc/shadow")
    );
    assert!(incus.guest_file(&file_url("/etc/shadow")).is_none());
}

#[test]
fn the_default_identity_fills_only_what_the_system_configuration_lacks() {
    let tmp = tempfile::tempdir().unwrap();
    let socket = tmp.path().join("incus.sock");
    let _api = guest_api(&socket);
    let system = |args: &[&str]| system_git(tmp.path(), args);
    let guest = sandbox_guest(&socket);

    guest.configure_identity().unwrap();
    assert_eq!(
        system(&["config", "--system", "--get", "user.name"]),
        (0, orbit_git::DEFAULT_USER_NAME.to_owned())
    );
    assert_eq!(
        system(&["config", "--system", "--get", "user.email"]),
        (0, orbit_git::DEFAULT_USER_EMAIL.to_owned())
    );

    // A value someone set is kept, and the other key still gets its default.
    assert_eq!(system(&["config", "--system", "user.name", "Someone"]).0, 0);
    assert_eq!(
        system(&["config", "--system", "--unset", "user.email"]).0,
        0
    );
    guest.configure_identity().unwrap();
    assert_eq!(
        system(&["config", "--system", "--get", "user.name"]),
        (0, "Someone".to_owned())
    );
    assert_eq!(
        system(&["config", "--system", "--get", "user.email"]),
        (0, orbit_git::DEFAULT_USER_EMAIL.to_owned())
    );

    // A checkout with no identity of its own commits under the system one.
    let repo = tmp.path().join("repo");
    let repo = repo.to_str().unwrap();
    assert_eq!(system(&["init", "-q", repo]).0, 0);
    let commit = ["-C", repo, "commit", "-q", "--allow-empty", "-m", "first"];
    assert_eq!(system(&commit).0, 0);
    assert_eq!(
        system(&["-C", repo, "log", "-1", "--format=%an <%ae>"]),
        (0, format!("Someone <{}>", orbit_git::DEFAULT_USER_EMAIL))
    );
    drop(std::os::unix::net::UnixStream::connect(&socket).unwrap());
}
