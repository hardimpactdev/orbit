//! A disposable `nats-server` for the opt-in live tests of this crate.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use uuid::Uuid;

/// The binary in `ORBIT_TEST_NATS_SERVER` with JetStream on a port it picks, stopped when dropped.
pub struct DisposableNats {
    child: Child,
    pub url: String,
    dir: PathBuf,
}

impl DisposableNats {
    pub async fn start() -> Self {
        let bin = std::env::var("ORBIT_TEST_NATS_SERVER")
            .expect("set ORBIT_TEST_NATS_SERVER to the test nats-server binary");
        let dir = std::env::temp_dir().join(format!("orbit-proto-nats-{}", Uuid::new_v4()));
        let ports = dir.join("ports");
        let store = dir.join("store");
        fs::create_dir_all(&ports).expect("create disposable NATS ports directory");

        let child = Command::new(bin)
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
            .arg(&store)
            .arg("--ports_file_dir")
            .arg(&ports)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn disposable local nats-server");

        let mut nats = Self {
            child,
            url: String::new(),
            dir,
        };
        nats.url = wait_for_nats_url(&ports).await;
        nats
    }
}

impl Drop for DisposableNats {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn wait_for_nats_url(ports_dir: &Path) -> String {
    for _ in 0..100 {
        let ports_file = fs::read_dir(ports_dir)
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| entry.path().extension().is_some_and(|ext| ext == "ports"));
        if let Some(entry) = ports_file
            && let Ok(bytes) = fs::read(entry.path())
            && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(url) = parsed["nats"][0].as_str()
        {
            return url.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nats-server wrote no ports file in {}", ports_dir.display());
}
