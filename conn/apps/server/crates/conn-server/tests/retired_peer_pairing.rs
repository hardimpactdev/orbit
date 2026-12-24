//! Orbit authorizes connections now, so the server no longer pairs peers by itself (2B-7).
//!
//! Each test runs the real `conn-server` binary on a temp `--state-dir` with synthetic data:
//!
//! - start prints no pairing URL and leaves an old `peer-links.json` and Gateway file as they were,
//! - `environment link-orbit` is an unknown command and writes nothing,
//! - only explicit `serve screen` opens a folder named `screen` when invoked by that name,
//! - `--help` lists no peer-link command,
//! - a session from `auth session issue` still reaches the server.
//!
//! The binary runs under the sealed runner (`tools/cargo-runner`): a throwaway HOME and no
//! provider or host CLI on `PATH`. The server listens on loopback port 0 and each test stops
//! its own child by PID.
#![cfg(unix)]

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The line the server prints once it listens (`serve.rs`).
const LISTENING: &str = "conn-server listening on http://";
const LIMIT: Duration = Duration::from_secs(60);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "conn-retired-pairing-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    /// A new empty folder inside this one.
    fn folder(&self, name: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(&path).expect("create folder");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_conn-server"));
    command
        .args(args)
        // A run never reads another base folder, port or mode from the shell.
        .env_remove("T3CODE_HOME")
        .env_remove("T3CODE_PORT")
        .env_remove("T3CODE_HOST")
        .env_remove("T3CODE_MODE")
        .env_remove("T3CODE_BOOTSTRAP_FD")
        // The status probes run no provider CLI.
        .env("CONN_CLAUDE_STATUS_PROBE", "off")
        .env("CONN_CODEX_STATUS_PROBE", "off")
        // Any Gateway address stays on loopback.
        .env("ORBIT_GATEWAY_URL", "https://127.0.0.1:1")
        .stdin(Stdio::null());
    command
}

fn path_str(path: &Path) -> &str {
    path.to_str().expect("utf8 path")
}

/// Runs one console command to its end, at most [`LIMIT`].
fn run_cli(args: &[&str]) -> Output {
    run_to_exit(&mut command(args))
}

fn run_to_exit(cmd: &mut Command) -> Output {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start conn-server");
    let deadline = Instant::now() + LIMIT;
    loop {
        match child.try_wait().expect("poll conn-server") {
            Some(_) => break,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "conn-server {:?} ran longer than {LIMIT:?}",
                    cmd.get_args().next()
                );
            }
            None => thread::sleep(Duration::from_millis(20)),
        }
    }
    child.wait_with_output().expect("collect output")
}

fn text(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// One GET over a plain socket. Returns the status and the body.
fn http_get(port: u16, path: &str, bearer: Option<&str>) -> Result<(u16, String), String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream =
        TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let auth = bearer
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n{auth}\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    let reply = String::from_utf8_lossy(&raw).into_owned();
    let status = reply
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("no HTTP status in {reply:?}"))?;
    let body = reply
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_owned())
        .unwrap_or_default();
    Ok((status, body))
}

/// A running `conn-server serve`. Dropping it kills the child, so a failed assertion leaves no
/// process behind.
struct Server {
    child: Child,
    port: u16,
    output: Arc<Mutex<String>>,
    readers: Vec<JoinHandle<()>>,
}

fn pump(
    stream: impl Read + Send + 'static,
    output: Arc<Mutex<String>>,
    listening: mpsc::Sender<String>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            if let Some(addr) = line.strip_prefix(LISTENING) {
                let _ = listening.send(addr.trim().to_owned());
            }
            let mut out = output.lock().unwrap_or_else(|e| e.into_inner());
            out.push_str(&line);
            out.push('\n');
        }
    })
}

impl Server {
    /// Starts the server and waits until its descriptor answers, at most [`LIMIT`].
    fn start(state: &Path, workdir: &Path) -> Self {
        Self::start_with(state, workdir, &["serve"])
    }

    fn start_with(state: &Path, workdir: &Path, args: &[&str]) -> Self {
        let mut child = command(args)
            .args([
                "--listen",
                "127.0.0.1:0",
                "--no-browser",
                "--state-dir",
                path_str(state),
            ])
            .current_dir(workdir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start conn-server serve");
        let output = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = mpsc::channel();
        let readers = vec![
            pump(
                child.stdout.take().expect("stdout"),
                output.clone(),
                tx.clone(),
            ),
            pump(child.stderr.take().expect("stderr"), output.clone(), tx),
        ];
        let mut server = Self {
            child,
            port: 0,
            output,
            readers,
        };
        let addr = rx
            .recv_timeout(LIMIT)
            .unwrap_or_else(|_| panic!("the server did not listen; output:\n{}", server.log()));
        server.port = addr
            .parse::<SocketAddr>()
            .unwrap_or_else(|e| panic!("bad listen address `{addr}`: {e}"))
            .port();
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Ok((200, _)) = http_get(server.port, "/.well-known/t3/environment", None) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the descriptor did not answer; output:\n{}",
                server.log()
            );
            thread::sleep(Duration::from_millis(100));
        }
        server
    }

    /// Everything the server printed so far, stdout and stderr.
    fn log(&self) -> String {
        self.output
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Stops the server with SIGTERM by its PID (SIGKILL after 20 s) and returns everything it
    /// printed.
    fn stop(&mut self) -> String {
        let pid = self.child.id().to_string();
        let _ = Command::new("kill")
            .args(["-TERM", &pid])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
                _ => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
            }
        }
        let readers = std::mem::take(&mut self.readers);
        let deadline = Instant::now() + Duration::from_secs(3);
        while readers.iter().any(|r| !r.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        self.log()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A peer link as an older server stored it: the row shape of `peers.rs`, far from expiry.
const OLD_PEER_LINKS: &str = r#"{
  "version": 1,
  "links": [
    {
      "environmentId": "env-synthetic-1",
      "secretName": "peer-link-synthetic-1",
      "label": "Synthetic peer",
      "urls": [
        "https://127.0.0.1:1"
      ],
      "access": "full-access",
      "linkedAtMs": 1760000000000,
      "expiresAtMs": 4102444800000,
      "lastReachedAtMs": null,
      "lastError": null
    }
  ]
}
"#;

/// The Gateway address an older `environment link-orbit` saved (`orbit_link.rs`).
const OLD_GATEWAY_FILE: &str = "https://127.0.0.1:1\n";

const RETIRED: [&str; 3] = ["pairingUrl", "/pair#token", "link-orbit"];

#[test]
fn startup_prints_no_pairing_url_and_keeps_an_old_link_file() {
    let dir = TempDir::new("startup");
    let state = dir.folder("state");
    let workdir = dir.folder("work");
    let seeded = [
        (state.join("peer-links.json"), OLD_PEER_LINKS),
        (state.join("orbit-gateway-url"), OLD_GATEWAY_FILE),
    ];
    for (file, content) in &seeded {
        fs::write(file, content).expect("seed state file");
    }

    let mut server = Server::start(&state, &workdir);
    // The descriptor answers, so the server is past the place that once printed the URL. Give
    // the output reader a moment to catch up.
    thread::sleep(Duration::from_millis(500));
    let output = server.stop();

    assert!(
        output.contains(LISTENING),
        "the captured output must hold the ready line, got:\n{output}"
    );
    for retired in RETIRED {
        assert!(
            !output.contains(retired),
            "start-up output must not contain `{retired}`, got:\n{output}"
        );
    }
    for (file, content) in &seeded {
        assert_eq!(
            fs::read(file).expect("read seeded file"),
            content.as_bytes(),
            "{} must keep its bytes across a start and a stop",
            file.display()
        );
    }
}

#[test]
fn retired_screen_command_cannot_implicitly_serve_a_directory() {
    let dir = TempDir::new("screen");
    let state = dir.folder("state");
    let workdir = dir.folder("work");
    fs::create_dir(workdir.join("screen")).expect("create screen project");

    for words in [&["screen"][..], &["screen", "status"]] {
        let output = run_to_exit(
            command(words)
                .current_dir(&workdir)
                .arg("--state-dir")
                .arg(&state)
                .env("T3CODE_PORT", "0"),
        );
        assert_eq!(output.status.code(), Some(2), "{words:?}");
        let expected = format!("unknown command `{}`", words.join(" "));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some(expected.as_str())
        );
        assert!(
            fs::read_dir(&state)
                .expect("read state dir")
                .next()
                .is_none(),
            "{words:?} must leave state untouched"
        );
    }

    let mut server = Server::start_with(&state, &workdir, &["serve", "screen"]);
    server.stop();
}

#[test]
fn retired_link_orbit_cli_is_an_unknown_command() {
    let dir = TempDir::new("link-orbit");
    let state = dir.folder("state");
    let state_arg = path_str(&state);
    let lines: [&[&str]; 2] = [
        &[
            "environment",
            "link-orbit",
            "env-1",
            "--state-dir",
            state_arg,
        ],
        &[
            "environment",
            "link-orbit",
            "env-1",
            "--gateway-url",
            "https://127.0.0.1:1",
            "--state-dir",
            state_arg,
        ],
    ];
    for args in lines {
        let output = run_cli(args);
        let shown = text(&output);
        assert!(
            !output.status.success(),
            "`conn-server {args:?}` must fail, got:\n{shown}"
        );
        assert!(
            shown.contains("unknown command `environment link-orbit env-1`"),
            "`conn-server {args:?}` must be an unknown command, got:\n{shown}"
        );
        let left: Vec<_> = fs::read_dir(&state)
            .expect("read state dir")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert!(
            left.is_empty(),
            "`conn-server {args:?}` must write nothing, left {left:?}"
        );
    }
}

#[test]
fn help_lists_no_peer_link_commands() {
    let dir = TempDir::new("help");
    let state = dir.folder("state");
    let state_arg = path_str(&state);
    for args in [
        &["--help", "--state-dir", state_arg][..],
        &["help", "--state-dir", state_arg][..],
    ] {
        let output = run_cli(args);
        let shown = text(&output);
        assert!(
            output.status.success(),
            "`conn-server {args:?}` must succeed, got:\n{shown}"
        );
        // A real usage text, so the checks below are not vacuous.
        assert!(
            shown.contains("conn-server pair") && shown.contains("auth session issue"),
            "`conn-server {args:?}` must print the usage, got:\n{shown}"
        );
        for retired in ["link-orbit", "unlink", "answerRequest", "peer-link"] {
            assert!(
                !shown.contains(retired),
                "`conn-server {args:?}` must not mention `{retired}`, got:\n{shown}"
            );
        }
    }
}

#[test]
fn an_authorized_session_still_reaches_the_server() {
    let dir = TempDir::new("session");
    let state = dir.folder("state");
    let workdir = dir.folder("work");
    let issued = run_cli(&[
        "auth",
        "session",
        "issue",
        "--label",
        "Retired pairing check",
        "--token-only",
        "--state-dir",
        path_str(&state),
    ]);
    assert!(
        issued.status.success(),
        "auth session issue failed:\n{}",
        text(&issued)
    );
    let token = String::from_utf8_lossy(&issued.stdout).trim().to_owned();
    assert!(
        token.len() >= 20 && !token.contains(char::is_whitespace),
        "unexpected token output ({} characters)",
        token.len()
    );

    let mut server = Server::start(&state, &workdir);
    let anonymous = http_get(server.port, "/api/auth/session", None);
    let authorized = http_get(server.port, "/api/auth/session", Some(&token));
    let output = server.stop();

    let (status, body) = authorized.expect("an authorized request");
    let body: String = body.split_whitespace().collect();
    assert_eq!(status, 200, "authorized request answered {status}: {body}");
    assert!(
        body.contains("\"authenticated\":true"),
        "the session must authenticate, got: {body}"
    );
    let (_, anonymous_body) = anonymous.expect("an anonymous request");
    let anonymous_body: String = anonymous_body.split_whitespace().collect();
    assert!(
        !anonymous_body.contains("\"authenticated\":true"),
        "a request without the token must not authenticate, got: {anonymous_body}"
    );
    for retired in RETIRED {
        assert!(
            !output.contains(retired),
            "the output must not contain `{retired}`, got:\n{output}"
        );
    }
}
