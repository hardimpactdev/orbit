//! `http.probe` with the Node's real `/usr/bin/curl` against a local HTTP server: no `.curlrc` under `HOME` or `CURL_HOME`
//! configures it, no proxy variable reaches it, it reads no `file://` URL, also not on a redirect, and a body of any size
//! answers with its status alone.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::json;

use super::*;

use super::probe_tests::{probe_fixture as probe, probe_status_fixture as probe_status};

/// Serves `response` to every connection on a free local port, until the test process ends.
fn serve(response: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
    let port = listener.local_addr().expect("an address").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let _ = stream.write_all(&response);
        }
    });
    port
}

fn ok(body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

/// A file whose text no answer of the server holds, and a `.curlrc` in each folder that would read it.
struct Trap {
    dir: tempfile::TempDir,
}

impl Trap {
    fn new(curlrc: &str) -> Self {
        let dir = tempfile::tempdir().expect("a scratch folder");
        std::fs::write(dir.path().join("marker"), b"TRAPPED").expect("marker");
        for home in ["home", "curl-home"] {
            std::fs::create_dir(dir.path().join(home)).expect("home");
            let rc = curlrc.replace("MARKER", &dir.path().join("marker").display().to_string());
            std::fs::write(dir.path().join(home).join(".curlrc"), rc).expect(".curlrc");
        }
        Self { dir }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn curl_home(&self) -> PathBuf {
        self.dir.path().join("curl-home")
    }
}

/// The Node's system, but every command runs with `HOME` and `CURL_HOME` at a trap's folders, as an executor started
/// with them would: `-q` alone keeps their `.curlrc` out.
struct Haunted {
    node: NodeSystem,
    home: PathBuf,
    curl_home: PathBuf,
}

impl System for Haunted {
    fn root(&self) -> &Path {
        self.node.root()
    }

    fn run(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.node.run(seconds, argv)
    }

    fn status_input(
        &self,
        seconds: u32,
        argv: &[String],
        _stdin: Option<&[u8]>,
    ) -> Result<(Option<i32>, Vec<u8>), String> {
        let output = Command::new("/usr/bin/timeout")
            .arg(seconds.to_string())
            .args(argv)
            .env_clear()
            .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
            .env("HOME", &self.home)
            .env("CURL_HOME", &self.curl_home)
            .output()
            .map_err(|error| error.to_string())?;
        Ok((output.status.code(), output.stdout))
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.node.change(seconds, argv)
    }

    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        self.node.run_clean(limit, argv)
    }

    fn blob(&self, sha256: &str) -> Result<Vec<u8>, String> {
        self.node.blob(sha256)
    }
}

fn haunted(trap: &Trap) -> Haunted {
    Haunted {
        node: NodeSystem::new(),
        home: trap.home(),
        curl_home: trap.curl_home(),
    }
}

#[test]
fn no_curlrc_under_home_or_curl_home_configures_the_probe() {
    let port = serve(ok(b"served"));
    let url = format!("http://127.0.0.1:{port}/");
    // A proxy nothing listens on: a probe that read the `.curlrc` would never reach the server.
    let trap = Trap::new("proxy = \"http://127.0.0.1:9\"\n");
    for (variable, home) in [("HOME", trap.home()), ("CURL_HOME", trap.curl_home())] {
        let trapped = Command::new("/usr/bin/curl")
            .args(["--silent", "--fail", &url])
            .env_clear()
            .env(variable, home)
            .status()
            .expect("curl");
        assert!(!trapped.success(), "{variable}: the trap is not read");
    }
    assert_eq!(
        probe(&haunted(&trap), &json!({"url": url, "budget_ms": 3000})),
        Ok(())
    );
}

#[test]
fn the_probe_environment_holds_only_a_fixed_path() {
    // A proxy variable, `HOME` and `CURL_HOME` set on the command are gone once it is cleaned.
    let mut command = Command::new("/usr/bin/env");
    command
        .env("http_proxy", "http://127.0.0.1:9")
        .env("HTTPS_PROXY", "http://127.0.0.1:9")
        .env("ALL_PROXY", "http://127.0.0.1:9")
        .env("HOME", "/trap")
        .env("CURL_HOME", "/trap");
    let output = crate::clean(&mut command).output().expect("env");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "PATH=/usr/sbin:/usr/bin:/sbin:/bin\n"
    );
    // The Node's probe command sees the same, whatever the executor inherited.
    let (code, out) = NodeSystem::new()
        .status_input(5, &["/usr/bin/env".to_owned()], None)
        .expect("env runs");
    assert_eq!(
        (code, String::from_utf8_lossy(&out).into_owned()),
        (Some(0), "PATH=/usr/sbin:/usr/bin:/sbin:/bin\n".to_owned())
    );
    // So a proxy variable is not used: the trap proxy would refuse; the local server answers.
    let port = serve(ok(b"direct"));
    let url = format!("http://127.0.0.1:{port}/");
    let trapped = Command::new("/usr/bin/curl")
        .args(["-q", "--silent", "--fail", &url])
        .env_clear()
        .env("http_proxy", "http://127.0.0.1:9")
        .status()
        .expect("curl");
    assert!(
        !trapped.success(),
        "the trap proxy is used when it reaches curl"
    );
    assert_eq!(
        probe(&NodeSystem::new(), &json!({"url": url, "budget_ms": 3000})),
        Ok(())
    );
}

#[test]
fn the_probe_reads_no_file_url_and_follows_no_redirect_to_one() {
    let trap = Trap::new("location\n");
    let marker = trap.dir.path().join("marker").display().to_string();
    assert_eq!(
        probe(
            &NodeSystem::new(),
            &json!({"url": format!("file://{marker}"), "budget_ms": 600})
        )
        .expect_err("file")
        .code,
        "host.input_invalid"
    );
    let port = serve(format!("HTTP/1.1 302 Found\r\nLocation: file://{marker}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes());
    let url = format!("http://127.0.0.1:{port}/");
    // curl with the probe's first arguments refuses the redirect to `file://` even when told to follow it.
    let mut argv: Vec<&str> = crate::probe::CURL_FIRST.to_vec();
    argv.extend(["--silent", "--location", &url]);
    let followed = Command::new("/usr/bin/curl")
        .args(&argv)
        .env_clear()
        .output()
        .expect("curl");
    assert_eq!(
        followed.status.code(),
        Some(1),
        "curl refuses an unsupported protocol"
    );
    assert!(!String::from_utf8_lossy(&followed.stdout).contains("TRAPPED"));
    // The probe, with a `.curlrc` that would follow redirects, answers the 302 itself: not a 2xx.
    assert_eq!(
        probe(&haunted(&trap), &json!({"url": url, "budget_ms": 600}))
            .expect_err("3xx")
            .code,
        "http.probe_unmet"
    );
    assert_eq!(
        probe_status(
            &haunted(&trap),
            &json!({"url": url, "budget_ms": 600, "status": 302})
        ),
        Ok(302)
    );
}

#[test]
fn a_body_of_any_size_answers_with_its_status_alone() {
    let large = vec![b'x'; crate::MAX_OUTPUT_BYTES + 10 * 1024];
    let port = serve(ok(&large));
    let url = format!("http://127.0.0.1:{port}/");
    for input in [
        json!({"url": url, "budget_ms": 3000, "status": 200}),
        json!({"url": url, "budget_ms": 3000, "status": "any"}),
        json!({"url": url, "budget_ms": 3000}),
    ] {
        assert_eq!(probe_status(&NodeSystem::new(), &input), Ok(200), "{input}");
    }
}
