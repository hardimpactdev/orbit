//! A `nats-server` with JetStream for the agent's live tests.

use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// A `nats-server -js` from `ORBIT_TEST_NATS_SERVER` on a port of its own choosing, stopped when dropped.
pub struct Nats {
    server: Child,
    pub url: String,
    _dir: tempfile::TempDir,
}

impl Nats {
    pub async fn start() -> Self {
        Self::start_with("").await
    }

    /// Kills the server.
    #[allow(dead_code, reason = "the library's tests only drop it")]
    pub fn stop(&self) {
        let pid = rustix::process::Pid::from_child(&self.server);
        rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
    }

    /// [`Self::start`] with `config` as its config file.
    pub async fn start_with(config: &str) -> Self {
        let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
            .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
        let dir = tempfile::tempdir().unwrap();
        let ports = dir.path().join("ports");
        std::fs::create_dir(&ports).unwrap();
        let file = dir.path().join("nats.conf");
        std::fs::write(&file, config).unwrap();
        let server = Command::new(binary)
            .arg("-c")
            .arg(file)
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
            .arg(dir.path().join("js"))
            .arg("--ports_file_dir")
            .arg(&ports)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut nats = Self {
            server,
            url: String::new(),
            _dir: dir,
        };
        for _ in 0..100 {
            let found = std::fs::read_dir(&ports)
                .into_iter()
                .flatten()
                .flatten()
                .find_map(|entry| {
                    let ports: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
                    ports["nats"][0].as_str().map(str::to_owned)
                });
            if let Some(url) = found {
                nats.url = url;
                return nats;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("nats-server wrote no ports file");
    }
}

impl Drop for Nats {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}
