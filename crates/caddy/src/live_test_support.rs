//! Tests against a real Caddy 2.11.7: a throwaway `caddy run --resume` on a temporary admin socket, with its home,
//! config and data folders in a temporary directory. Set `ORBIT_TEST_CADDY` to opt in.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};

use crate::{Base, Caddy, Site, State, build};

fn binary() -> Option<PathBuf> {
    std::env::var_os("ORBIT_TEST_CADDY")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

/// A port nothing listens on, never the same twice in this process. Caddy binds its ports with `SO_REUSEPORT`, so two
/// test Caddys given the same port would share its connections. The port lies below the kernel's ephemeral range, so no
/// outgoing connection or `:0` listener of the tests takes it before Caddy binds it.
fn free_port() -> u16 {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let ephemeral: u32 = std::fs::read_to_string("/proc/sys/net/ipv4/ip_local_port_range")
        .ok()
        .and_then(|r| r.split_whitespace().next()?.parse().ok())
        .unwrap_or(32_768);
    let first = ephemeral.saturating_sub(10_000).max(1_024);
    let span = ephemeral - first;
    let offset = std::process::id() % 1_000 * 10;
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = u16::try_from(first + (offset + n) % span).unwrap();
        if std::net::TcpListener::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
    }
}

/// A backend that answers every request with 200 and its `name`.
pub async fn backend(name: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{name}",
                    name.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    port
}

/// One plain HTTP request from loopback; answers the status and body, or `(0, "")` when the connection closed before
/// any answer.
async fn get(port: u16, host: &str) -> (u16, String) {
    let request = format!("GET / HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut answer = String::new();
    if stream.write_all(request.as_bytes()).await.is_err()
        || stream.read_to_string(&mut answer).await.is_err()
    {
        answer.clear();
    }
    let status = answer
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = answer
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

/// The answer to `host` once Caddy serves what `settled` expects, or the last answer after [`SETTLE`].
///
/// Caddy answers a change once its new servers listen and the old servers' shutdown has started, not ended. Each
/// configuration binds its own listener on the port (`SO_REUSEPORT`), so until the old server closes its listener, a new
/// connection can still reach it: it answers from the old configuration, or closes the connection unanswered once its
/// shutdown began. Caddy reports neither when that ends, so a check right after a change sends the request again on a
/// new connection until the answer is the one the new configuration gives.
pub async fn answer(port: u16, host: &str, settled: impl Fn(u16, &str) -> bool) -> (u16, String) {
    let deadline = tokio::time::Instant::now() + SETTLE;
    loop {
        let (status, body) = get(port, host).await;
        if settled(status, &body) || tokio::time::Instant::now() >= deadline {
            return (status, body);
        }
    }
}

/// How long an old server may keep accepting after a change: until its shutdown runs on a CPU again.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(5);

/// Asserts that `host` answers `status` with `body` once the last change settled.
pub async fn serves(port: u16, host: &str, status: u16, body: &str) {
    let got = answer(port, host, |s, b| s == status && b == body).await;
    assert_eq!(got, (status, body.to_owned()), "{host}");
}

pub struct Live {
    dir: tempfile::TempDir,
    binary: PathBuf,
    child: Option<Child>,
    pub caddy: Caddy,
    pub http: u16,
    /// Caddy's log lines, and a wake-up for each new one.
    log: Arc<(std::sync::Mutex<Vec<String>>, tokio::sync::Notify)>,
}

impl Live {
    /// Starts Caddy from its base configuration. Behind a coexistence port, so private sites answer plain HTTP from
    /// loopback and the tests need no TLS.
    pub async fn start() -> Option<Self> {
        Self::start_with_storage(|_| ()).await
    }

    async fn start_with_storage(seed: impl FnOnce(&Path)) -> Option<Self> {
        let Some(binary) = binary() else {
            eprintln!("no Caddy binary: set ORBIT_TEST_CADDY to run the live Caddy tests");
            return None;
        };
        let dir = tempfile::Builder::new()
            .prefix("orbit-caddy-")
            .tempdir_in("/tmp")
            .unwrap();
        let http = free_port();
        let base = Base {
            admin_socket: dir.path().join("admin.sock").display().to_string(),
            storage: dir.path().join("storage").display().to_string(),
            http_port: http,
            https_port: free_port(),
            authority: None,
            root_sha256: None,
        };
        seed(Path::new(&base.storage));
        let config = serde_json::to_vec(&build::config(&base, &State::default())).unwrap();
        std::fs::write(dir.path().join("base.json"), config).unwrap();
        let socket = base.admin_socket.clone();
        let caddy = Caddy::new(socket, base, dir.path().join("agent/caddy.json"));
        let mut live = Self {
            dir,
            binary,
            child: None,
            caddy,
            http,
            log: Arc::default(),
        };
        live.run().await;
        Some(live)
    }

    /// `caddy run --resume`: the last saved configuration, or the base one. Returns once Caddy serves.
    async fn run(&mut self) {
        let home = self.dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut child = Command::new(&self.binary)
            .args(["run", "--resume", "--config"])
            .arg(self.dir.path().join("base.json"))
            .env_clear()
            .env("HOME", &home)
            .env("VP_HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .env("XDG_DATA_HOME", &home)
            .env("REVERB_REGISTRY_TOKEN", "registry-token")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stderr.take().unwrap()).lines();
        // Caddy logs once it serves its first configuration; the rest of its log is drained in the background.
        let mut early = Vec::new();
        loop {
            let Some(line) = lines.next_line().await.unwrap() else {
                panic!("caddy exited before it served: {early:#?}");
            };
            if line.contains("serving initial configuration") {
                break;
            }
            early.push(line);
        }
        let echo = std::env::var_os("ORBIT_TEST_CADDY_LOG").is_some();
        let log = Arc::clone(&self.log);
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                if echo {
                    eprintln!("caddy: {line}");
                }
                log.0.lock().unwrap().push(line);
                log.1.notify_waiters();
            }
        });
        self.child = Some(child);
    }

    #[cfg(test)]
    async fn stop(&mut self) {
        // Caddy saved the configuration when it applied it, so even a kill keeps it.
        if let Some(mut child) = self.child.take() {
            child.kill().await.unwrap();
        }
    }

    /// Returns once Caddy logged that it holds a certificate for `domain`; it obtains one just after a load.
    #[cfg(test)]
    async fn certificate(&self, domain: &str) {
        let identifier = format!("\"identifier\":\"{domain}\"");
        loop {
            let logged = self.log.1.notified();
            let held = self.log.0.lock().unwrap().iter().any(|l| {
                l.contains(&identifier)
                    && (l.contains("certificate obtained successfully")
                        || l.contains("certificate is already managed"))
            });
            if held {
                return;
            }
            logged.await;
        }
    }

    fn site(v: Value) -> Site {
        serde_json::from_value(v).unwrap()
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

pub fn dev(id: i64, domain: &str, port: u16) -> Site {
    Live::site(json!({"id": id, "domain": domain, "publication": "private",
        "upstream": format!("http://127.0.0.1:{port}"), "instance_id": id}))
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod tests;
