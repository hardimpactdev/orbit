//! Keep the internet door's last policy across broker disconnects and agent restarts.
//! Only the agent needs credentials for the Hub. The proxy has read-only access to the directory.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use orbit_agent::{Notice, Uplink};
use orbit_proto::ask;
use orbit_proto::egress::{self, Snapshot};
use tokio::sync::watch;
use tokio_util::bytes::Bytes;

/// Keep the policy in a root-owned directory separate from the volatile owner list.
#[cfg(target_os = "linux")]
pub(crate) fn directory(user: &str) -> PathBuf {
    Path::new("/var/lib").join(user)
}

/// How long the Hub may take to answer.
const ANSWER: Duration = Duration::from_secs(10);

pub(crate) async fn follow(
    uplink: Uplink,
    connection: watch::Receiver<(u64, bool)>,
    directory: PathBuf,
) -> anyhow::Result<()> {
    let path = directory.join("egress.json");
    sessions(connection, || async {
        // Queue changes while fetching the authoritative snapshot. Drop the
        // subscription with the session, never the last successfully installed file.
        let mut changes = uplink.changes(Notice::Egress, egress::updates).await?;
        let mut head = None;
        loop {
            let head_now = match head {
                Some(head) => head,
                None => uplink.ask(ask::EGRESS, Bytes::new(), ANSWER).await?,
            };
            install(&path, &whole(&uplink, head_now).await?)?;
            head = changes.next().await?;
        }
    })
    .await
}

/// The policy that begins with `head`, once all of its parts came.
async fn whole(uplink: &Uplink, head: Bytes) -> std::io::Result<Bytes> {
    let part = |part: Vec<u8>| async move {
        let answer = uplink.ask(ask::EGRESS, part, ANSWER).await;
        answer.map_err(std::io::Error::other)
    };
    egress::assemble_from(head, part).await
}

async fn sessions<F: Future<Output = anyhow::Result<()>>>(
    mut connection: watch::Receiver<(u64, bool)>,
    mut sync: impl FnMut() -> F,
) -> anyhow::Result<()> {
    loop {
        connection.wait_for(|(_, online)| *online).await?;
        let result: anyhow::Result<()> = tokio::select! {
            biased;
            change = connection.changed() => { change?; continue; }
            result = sync() => result,
        };
        if let Err(error) = result {
            tracing::warn!(%error, "egress sync failed, retaining last policy");
            tokio::select! {
                change = connection.changed() => change?,
                () = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
        }
    }
}

/// Import is a blocking executor action. Do not start a transferred guest until
/// the Hub has reconciled incoming placement and its policy is on disk.
#[cfg(target_os = "linux")]
pub(crate) fn before_import(
    ctx: &crate::executor::Context,
    link: &crate::executor::Link,
    id: u64,
) -> Result<(), String> {
    let path = directory(&crate::executor::roles::egress::user(&ctx.roles)).join("egress.json");
    import(link, &path, id)
}

#[cfg(target_os = "linux")]
fn import(link: &crate::executor::Link, path: &Path, id: u64) -> Result<(), String> {
    let result: anyhow::Result<()> = link.runtime.block_on(async {
        let import = serde_json::to_vec(&egress::Request::Import)?;
        let head = link.uplink.ask(ask::EGRESS, import, ANSWER).await?;
        let body = whole(&link.uplink, head).await?;
        require_member(path, &body, id)
    });
    result.map_err(|error| format!("instance.host_unavailable: incoming egress policy: {error}"))
}

#[cfg(any(test, target_os = "linux"))]
fn require_member(path: &Path, body: &[u8], id: u64) -> anyhow::Result<()> {
    let current = install(path, body)?;
    anyhow::ensure!(current.instances.contains_key(&id), "missing Instance {id}");
    Ok(())
}

fn install(path: &Path, bytes: &[u8]) -> anyhow::Result<Snapshot> {
    // The watcher and import actions can receive different revisions concurrently.
    static WRITER: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let incoming = Snapshot::decode(bytes)?;
    anyhow::ensure!(incoming.revision > 0, "missing egress revision");
    let _writer = WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match std::fs::read(path) {
        Ok(previous) => {
            let previous = Snapshot::decode(&previous)?;
            if incoming.revision <= previous.revision {
                return Ok(previous);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    // Owner convergence grants the proxy group access to this root-owned directory.
    orbit_atomic_file::Publish::new(0o644)
        .create_parent(0o750)
        .write(path, bytes)?;
    Ok(incoming)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn egress_enforce_import_requires_current_destination_membership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let empty = br#"{"revision":1,"origin":null,"instances":{}}"#;
        let incoming =
            br#"{"revision":2,"origin":null,"instances":{"7":{"allow":["example.org"]}}}"#;
        let rollback = br#"{"revision":3,"origin":null,"instances":{}}"#;
        assert!(require_member(&path, empty, 7).is_err());
        require_member(&path, incoming, 7).unwrap();
        install(&path, rollback).unwrap();
        assert!(require_member(&path, incoming, 7).is_err());
        assert_eq!(std::fs::read(path).unwrap(), rollback);
    }

    #[tokio::test]
    async fn egress_enforce_keeps_last_policy_on_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let (sender, connection) = watch::channel((1, true));
        let mut replies = [
            br#"{"revision":5,"origin":null,"instances":{"7":{"allow":["example.org"]}}}"#
                .as_slice(),
            br#"{"revision":4,"origin":null,"instances":{}}"#,
            br#"{"revision":6,"origin":null,"instances":{}}"#,
        ]
        .into_iter();
        let watcher = sessions(connection, || {
            install(&path, replies.next().unwrap()).unwrap();
            std::future::pending()
        });
        tokio::pin!(watcher);
        for (generation, online, expected) in
            [(1, true, 5), (2, false, 5), (3, true, 5), (5, true, 6)]
        {
            sender.send_replace((generation, online));
            assert!(futures::poll!(&mut watcher).is_pending());
            let saved = Snapshot::decode(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved.revision, expected);
            assert_eq!(saved.instances.contains_key(&7), expected == 5);
        }
    }

    /// The Hub's policy for the node, as it would send it in frames of 200 bytes.
    #[cfg(target_os = "linux")]
    fn answer(policy: &Snapshot, request: &[u8]) -> Vec<u8> {
        let (head, parts) = policy.encode(200).unwrap();
        if request.is_empty() {
            return head.into();
        }
        match serde_json::from_slice(request).unwrap() {
            egress::Request::Import => head.into(),
            egress::Request::Part { revision, index } => {
                assert_eq!(revision, policy.revision);
                parts[index].clone().into()
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn policy(revision: u64, instance: u64) -> Snapshot {
        let allow = (0..200)
            .map(|name| format!("{:x}.example.org", name * 7_919_u64.pow(3) + revision))
            .collect();
        Snapshot {
            revision,
            origin: None,
            instances: [(instance, egress::Instance { allow })].into(),
        }
    }

    /// Over the message bus: a policy larger than one frame comes whole. The node reads it at the start, after a notice, and
    /// after a connection whose notices it missed, and keeps the last one while it is away. An import brings its own.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread")]
    async fn egress_over_the_bus_is_read_again_after_a_notice_and_after_a_missed_one() {
        use crate::test_bus::{Line, eventually};
        use std::sync::{Arc, Mutex};

        let mut line = Line::start().await;
        let current = Arc::new(Mutex::new(policy(1, 7)));
        assert!(current.lock().unwrap().encode(200).unwrap().1.len() > 5);
        let held = Arc::clone(&current);
        let asked = move |request: &[u8]| Ok(answer(&held.lock().unwrap(), request));
        line.answer(ask::EGRESS, asked).await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let saved = || Snapshot::decode(&std::fs::read(&path).ok()?).ok();
        let follower = follow(line.uplink(), line.connection(), dir.path().to_owned());
        let follower = tokio::spawn(follower);
        eventually("the first policy", || saved() == Some(policy(1, 7))).await;

        *current.lock().unwrap() = policy(2, 8);
        line.notify(Notice::Egress).await;
        eventually("the changed policy", || saved() == Some(policy(2, 8))).await;

        line.cut().await;
        *current.lock().unwrap() = policy(3, 9);
        assert_eq!(saved(), Some(policy(2, 8)), "the last one stays in force");
        line.mend().await;
        eventually("the missed policy", || saved() == Some(policy(3, 9))).await;
        follower.abort();

        *current.lock().unwrap() = policy(4, 10);
        let link = crate::executor::Link {
            uplink: line.uplink(),
            runtime: tokio::runtime::Handle::current(),
        };
        let imported = tokio::task::spawn_blocking(move || {
            let missing = import(&link, &path, 11).unwrap_err();
            assert!(missing.contains("missing Instance 11"), "{missing}");
            import(&link, &path, 10).unwrap();
            Snapshot::decode(&std::fs::read(path).unwrap()).unwrap()
        });
        assert_eq!(imported.await.unwrap(), policy(4, 10));
    }

    #[test]
    fn egress_enforce_ignores_older_revision_on_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress.json");
        let restricted =
            br#"{"revision":5,"origin":null,"instances":{"7":{"allow":["example.org"]}}}"#;
        install(&path, restricted).unwrap();
        for revision in [4, 5] {
            let stale = serde_json::json!({"revision":revision,"origin":null,"instances":{}});
            install(&path, &serde_json::to_vec(&stale).unwrap()).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), restricted);
        }
        let current = br#"{"revision":6,"origin":null,"instances":{}}"#;
        install(&path, current).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), current);
    }
}
