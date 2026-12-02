//! Run with tests/live/run.py and the pinned NATS server.
#![cfg(feature = "ws")]

use orbit_relay::client::{RelayClient, RelayError};
use std::path::Path;

async fn connection(
    dir: &Path,
    target: Option<(&str, u64)>,
) -> Result<
    (
        async_nats::Client,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ),
    RelayError,
> {
    let (errors, receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut options = async_nats::ConnectOptions::new()
        .add_root_certificates(dir.join("ca.pem"))
        .event_callback(move |event| {
            if let async_nats::Event::ServerError(error) = event {
                let _ = errors.send(error.to_string());
            }
            async {}
        });
    if let Some((environment, generation)) = target {
        let credential = std::fs::read_to_string(dir.join(format!("{generation}.token")))?;
        options = options.user_and_password(
            format!("conn-target:{environment}:{generation}"),
            credential.trim().to_owned(),
        );
    }
    let url = format!("wss://127.0.0.1:{}", std::env::var("ORBIT_NATS_WS_PORT")?);
    Ok((options.connect(url).await?, receiver))
}

#[test]
#[ignore = "requires the isolated Gateway and nats-server started by tests/live/run.py"]
fn websocket_replay() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("RELAY_TEST_DIR")?);
            let mut first = RelayClient::new(connection(&dir, None).await?.0)
                .events()
                .await?;
            let mut second = RelayClient::new(connection(&dir, None).await?.0)
                .events()
                .await?;
            let first = first.next().await?.expect("record").0;
            let second = second.next().await?.expect("independent record").0;
            assert_eq!(first, second);
            let longest = "é".repeat(255);
            for (env, generation, edges) in [
                ("a", 1, vec![11]),
                ("a.1", 2, vec![22]),
                (longest.as_str(), 3, vec![33]),
            ] {
                let client = RelayClient::new(connection(&dir, Some((env, generation))).await?.0);
                let mut notices = client.revocations(&env.parse()?, generation).await?;
                let notice = notices.next().await?.expect("revocation").0;
                assert_eq!(notice.environment_id.as_str(), env);
                assert_eq!(notice.generation, generation);
                assert_eq!(notice.edge_ids, edges);
            }
            Ok::<(), RelayError>(())
        })
        .expect("live relay verification");
}

#[test]
#[ignore = "requires tests/live/run.py"]
fn broker_enforces_connection_and_target_permissions() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("RELAY_TEST_DIR")?);
            let (first, _) = connection(&dir, None).await?;
            let (second, mut errors) = connection(&dir, None).await?;
            let info = first.server_info();
            let other_inbox = format!("_INBOX.conn-c-{}-{}.probe", info.server_id, info.client_id);
            let _subscription = second.subscribe(other_inbox.clone()).await?;
            let denied = tokio::time::timeout(std::time::Duration::from_secs(3), errors.recv())
                .await?
                .expect("broker denial");
            assert!(denied.contains(&other_inbox), "{denied}");
            let (target, mut errors) = connection(&dir, Some(("a", 1))).await?;
            let info = target.server_info();
            for (environment, generation) in [("a.1", 1), ("a", 2)] {
                let scope =
                    orbit_relay::subjects::target_revoked(&environment.parse()?, generation);
                let subject = format!(
                    "relay.open.TARGET_NOTICES.conn-t-{}-{}.{}",
                    info.server_id, info.client_id, scope
                );
                target.publish(subject.clone(), "".into()).await?;
                let denied = tokio::time::timeout(std::time::Duration::from_secs(3), errors.recv())
                    .await?
                    .expect("broker denial");
                assert!(denied.contains(&subject), "{denied}");
            }
            Ok::<(), RelayError>(())
        })
        .expect("live relay verification");
}

#[test]
#[ignore = "requires the legacy signer phase of tests/live/run.py"]
fn rollback_rejects_legacy_issuer() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("RELAY_TEST_DIR")?);
            let error = connection(&dir, None).await.expect_err("rollback admitted");
            assert!(
                error.to_string().to_lowercase().contains("authorization"),
                "{error}"
            );
            Ok::<(), RelayError>(())
        })
        .expect("legacy signer rejected");
}
