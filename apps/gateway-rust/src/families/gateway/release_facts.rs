use std::process::Stdio;

use serde::Serialize;
use serde_json::Value;
use tokio::io::AsyncWriteExt as _;

use super::release_layout::is_sha;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ReleaseFact {
    Delivery { commit: String, gateway: i64 },
    Listing { commit: String },
    Run { id: i64 },
}

impl ReleaseFact {
    fn valid(&self) -> bool {
        match self {
            Self::Delivery { commit, gateway } => is_sha(commit) && *gateway > 0,
            Self::Listing { commit } => is_sha(commit),
            Self::Run { id } => *id > 0,
        }
    }

    pub(super) async fn read(self) -> Option<Value> {
        if !self.valid() {
            return None;
        }
        let input = serde_json::to_string(&self).ok()?;

        let php = std::env::var_os("ORBIT_RUST_RELEASE_FACTS_PHP")?;
        let script = std::env::var_os("ORBIT_RUST_RELEASE_FACTS_SCRIPT")?;
        let mut child = tokio::process::Command::new(php)
            .arg(script)
            .arg("release-facts")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        child.stdin.take()?.write_all(input.as_bytes()).await.ok()?;
        let output =
            tokio::time::timeout(std::time::Duration::from_secs(8), child.wait_with_output())
                .await
                .ok()?
                .ok()?;
        if !output.status.success() {
            return None;
        }
        serde_json::from_slice(&output.stdout).ok()
    }
}
