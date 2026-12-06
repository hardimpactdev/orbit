//! `http.probe` with the Node's real `/usr/bin/curl` against a local HTTP server: no `.curlrc` under `HOME` or `CURL_HOME`
//! configures it, no proxy variable reaches it, it reads no `file://` URL, also not on a redirect, and `--max-filesize`
//! stops a body above the cap.

use std::io::{Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use super::*;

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

    fn status(&self, seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        self.node.status(seconds, argv)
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
        node: NodeSystem::new("/nonexistent"),
        home: trap.home(),
        curl_home: trap.curl_home(),
    }
}

#[test]
fn no_curlrc_under_home_or_curl_home_configures_the_probe() {
    let port = serve(ok(b"served"));
    let url = format!("http://127.0.0.1:{port}/");
    let trap = Trap::new("url = \"file://MARKER\"\n");
    // The trap works: curl without `-q` reads the `.curlrc` under `HOME` and under `CURL_HOME`, and the file URL in it.
    for (variable, home) in [("HOME", trap.home()), ("CURL_HOME", trap.curl_home())] {
        let output = Command::new("/usr/bin/curl")
            .args(["--silent", &url])
            .env_clear()
            .env(variable, home)
            .output()
            .expect("curl");
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("TRAPPED"),
            "{variable}: the trap is not read"
        );
    }
    let system = haunted(&trap);
    assert_eq!(
        probe(
            &system,
            &json!({"url": url, "budget_ms": 3000, "contains": ["served"], "lacks": ["TRAPPED"]})
        ),
        Ok(Probed { output: None })
    );
    assert_eq!(
        probe(&system, &json!([url, 3000, ["served"]])),
        Ok(Probed { output: None })
    );
    let probed = probe(
        &system,
        &json!({"url": url, "budget_ms": 3000, "answer": "body"}),
    )
    .expect("served");
    assert_eq!(
        serde_json::from_str::<Value>(&probed.output.expect("output")).expect("JSON"),
        json!({"body": "served"})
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
    let (code, out) = NodeSystem::new("/nonexistent")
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
        probe(
            &NodeSystem::new("/nonexistent"),
            &json!({"url": url, "budget_ms": 3000, "prefix": "direct"})
        ),
        Ok(Probed { output: None })
    );
}

#[test]
fn the_probe_reads_no_file_url_and_follows_no_redirect_to_one() {
    let trap = Trap::new("location\n");
    let marker = trap.dir.path().join("marker").display().to_string();
    for input in [
        json!({"url": format!("file://{marker}"), "budget_ms": 600}),
        json!([format!("file://{marker}"), 600]),
        json!({"url": format!("file://{marker}"), "budget_ms": 600, "answer": "body"}),
    ] {
        assert_eq!(
            probe(&NodeSystem::new("/nonexistent"), &input)
                .expect_err("file")
                .code,
            "host.input_invalid",
            "{input}"
        );
    }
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
    // The probe, with a `.curlrc` that would follow redirects: main's shape answers the 302's empty body, a request misses.
    let system = haunted(&trap);
    assert_eq!(
        probe(
            &system,
            &json!({"url": url, "budget_ms": 600, "contains": ["TRAPPED"]})
        )
        .expect_err("unread")
        .code,
        "http.probe_unmet"
    );
    assert_eq!(
        probe(
            &system,
            &json!({"url": url, "budget_ms": 600, "answer": "body"})
        )
        .expect_err("3xx")
        .code,
        "http.probe_unmet"
    );
}

/// Serves `responses` in turn, the last one to every later connection, and counts the requests.
fn serve_counted(responses: Vec<Vec<u8>>) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::Ordering;
    let listener = TcpListener::bind("127.0.0.1:0").expect("a local port");
    let port = listener.local_addr().expect("an address").port();
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let served = std::sync::Arc::clone(&count);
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
            let index = served
                .fetch_add(1, Ordering::SeqCst)
                .min(responses.len() - 1);
            let _ = stream.write_all(&responses[index]);
        }
    });
    (port, count)
}

/// A 200 whose body has no `Content-Length`: chunked, in chunks of 4 KiB.
fn chunked(body: &[u8]) -> Vec<u8> {
    let mut response =
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
    for part in body.chunks(4096) {
        response.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
        response.extend_from_slice(part);
        response.extend_from_slice(b"\r\n");
    }
    response.extend_from_slice(b"0\r\n\r\n");
    response
}

#[test]
fn max_filesize_ends_a_request_with_too_large_after_one_read() {
    use std::sync::atomic::Ordering;
    let cap = orbit_executor_core::relay::MAX_OUTPUT_BYTES;
    let system = NodeSystem::new("/nonexistent");
    // With and without a `Content-Length`, curl stops at the cap (exit 63): the probe ends at once with
    // `http.probe_too_large`, and the smaller body a second request would get is never read.
    for (shape, large) in [
        ("content-length", ok(&vec![b'a'; cap + 1])),
        ("chunked", chunked(&vec![b'a'; cap + 1])),
    ] {
        for input in [json!({"answer": "body"}), json!({"prefix": "a"})] {
            let (port, count) = serve_counted(vec![large.clone(), ok(b"a small body")]);
            let mut order = json!({"url": format!("http://127.0.0.1:{port}/"), "budget_ms": 3000});
            order
                .as_object_mut()
                .expect("an object")
                .extend(input.as_object().expect("an object").clone());
            assert_eq!(
                probe(&system, &order).expect_err("too large").code,
                "http.probe_too_large",
                "{shape} {input}"
            );
            assert_eq!(
                count.load(Ordering::SeqCst),
                1,
                "{shape} {input}: exactly one request"
            );
        }
    }
    // Main's shape keeps main's reading: no cap.
    let port = serve(ok(&vec![b'a'; cap + 1]));
    assert_eq!(
        probe(
            &system,
            &json!({"url": format!("http://127.0.0.1:{port}/"), "budget_ms": 3000, "contains": ["aaa"]})
        ),
        Ok(Probed { output: None })
    );
    // At the cap, curl reads it, chunked too.
    for body in [ok(&vec![b'a'; cap]), chunked(&vec![b'a'; cap])] {
        let port = serve(body);
        assert_eq!(
            probe(
                &system,
                &json!({"url": format!("http://127.0.0.1:{port}/"), "budget_ms": 3000, "prefix": "a"})
            ),
            Ok(Probed { output: None })
        );
    }
}

/// The Node's own system reads a plain-HTTP probe of main's shape natively: no curl process runs.
#[test]
fn the_node_reads_a_plain_http_probe_natively_and_retries_a_refused_connection() {
    let node = NodeSystem::new("/nonexistent");
    let port = serve(ok(b"{\"healthy\":true}"));
    let url = format!("http://127.0.0.1:{port}/api/health");
    assert!(probe(&node, &json!({"url": url, "budget_ms": 2000, "contains": ["healthy"]})).is_ok());
    let failing = serve(b"HTTP/1.1 500 X\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno".to_vec());
    let unmet = probe(&node, &json!({"url": format!("http://127.0.0.1:{failing}/"), "budget_ms": 600}))
        .expect_err("a 500 is curl --fail's failure");
    assert_eq!(unmet.code, "http.probe_unmet");
    // A redirect is not followed: its own answer is the read, as curl without `-L` reads it.
    let moved = serve(b"HTTP/1.1 302 X\r\nLocation: file:///etc/passwd\r\nContent-Length: 5\r\nConnection: close\r\n\r\nmoved".to_vec());
    assert!(probe(&node, &json!({"url": format!("http://127.0.0.1:{moved}/"), "budget_ms": 600, "contains": ["moved"]})).is_ok());
    // A server that starts listening only after the first reads is still read within the budget.
    let late = TcpListener::bind("127.0.0.1:0").expect("a local port");
    let late_port = late.local_addr().expect("an address").port();
    drop(late);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(700));
        let listener = TcpListener::bind(("127.0.0.1", late_port)).expect("the same port");
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut chunk = [0_u8; 1024];
            let _ = stream.read(&mut chunk);
            let _ = stream.write_all(&ok(b"up"));
        }
    });
    assert!(probe(&node, &json!({"url": format!("http://127.0.0.1:{late_port}/"), "budget_ms": 5000, "contains": ["up"]})).is_ok());
}

#[test]
fn a_native_read_answers_status_and_body_and_refuses_a_body_past_its_cap() {
    let port = serve(ok(b"body"));
    assert_eq!(
        probe::native_get(&format!("http://127.0.0.1:{port}/"), Duration::from_secs(2)),
        Ok((200, b"body".to_vec()))
    );
    let huge = vec![b'x'; 8 * 1024 * 1024 + 1];
    let big = serve(ok(&huge));
    assert!(probe::native_get(&format!("http://127.0.0.1:{big}/"), Duration::from_secs(5)).is_err());
}
