//! Keep the internet door's last policy across broker disconnects and agent restarts.
//! Only the agent needs NATS credentials. The proxy has read-only access to the directory.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use futures::StreamExt as _;
use orbit_proto::egress::{self, Snapshot};
use tokio::sync::watch;

pub(crate) async fn follow(
    client: async_nats::Client,
    prefix: String,
    node: String,
    connection: watch::Receiver<(u64, bool)>,
    directory: PathBuf,
) -> anyhow::Result<()> {
    let path = directory.join("egress.json");
    let request = egress::request(&prefix, &node);
    let subject = egress::updates(&prefix, &node);
    sessions(connection, || async {
        // Queue changes while fetching the authoritative snapshot. Drop the
        // subscription with the session, never the last successfully installed file.
        let mut updates = client.subscribe(subject.clone()).await?;
        client.flush().await?;
        let reply = client.request(request.clone(), Default::default()).await?;
        install(&path, &reply.payload)?;
        while let Some(message) = updates.next().await {
            install(&path, &message.payload)?;
        }
        anyhow::bail!("egress subscription ended")
    })
    .await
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

fn install(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let incoming = Snapshot::decode(bytes)?;
    let revision = match std::fs::read(path) {
        Ok(previous) => Snapshot::decode(&previous)?.revision,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error.into()),
    };
    if incoming.revision > revision {
        // Owner convergence grants the proxy group access to this root-owned directory.
        orbit_atomic_file::Publish::new(0o644)
            .create_parent(0o750)
            .write(path, bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
