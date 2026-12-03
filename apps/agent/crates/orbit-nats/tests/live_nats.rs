//! Run with tests/live/run.py and the pinned NATS server.
#![cfg(feature = "ws")]

use orbit_nats::{
    client::{NatsClient, NatsError},
    events::{AuthorityRevokedNotice, EventEnvelope},
};
use std::path::Path;

/// The service subject prefixes a WebSocket client may use: `nats` for [`NatsClient`], and `relay`, the temporary alias for
/// `conn-server 0.6.6`.
const PREFIXES: [&str; 2] = ["nats", "relay"];

async fn connection(
    dir: &Path,
    target: Option<(&str, u64)>,
) -> Result<
    (
        async_nats::Client,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ),
    NatsError,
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

fn consumer_name(client: &async_nats::Client, role: &str) -> String {
    let info = client.server_info();
    format!("conn-{role}-{}-{}", info.server_id, info.client_id)
}

/// The requests `conn-server 0.6.6` makes on the `relay.*` alias: open the connection's consumer, read its info, pull one
/// message.
async fn legacy_pull(
    client: &async_nats::Client,
    role: &str,
    stream: &str,
    scope: &str,
) -> Result<async_nats::jetstream::Message, NatsError> {
    let name = consumer_name(client, role);
    let request = |subject: String, payload: &'static str| {
        let request = async_nats::Request::new()
            .inbox(format!("_INBOX.{name}.{}", client.new_inbox()))
            .payload(payload.into())
            .timeout(Some(std::time::Duration::from_secs(5)));
        client.send_request(subject, request)
    };
    let opened = request(format!("relay.open.{stream}.{name}.{scope}"), "").await?;
    let opened: serde_json::Value = serde_json::from_slice(&opened.payload)?;
    assert_eq!(opened["name"].as_str(), Some(name.as_str()), "{opened}");
    let info = request(format!("relay.INFO.{stream}.{name}"), "").await?;
    let info: serde_json::Value = serde_json::from_slice(&info.payload)?;
    assert_eq!(info["name"].as_str(), Some(name.as_str()), "{info}");
    let message = request(
        format!("relay.MSG.NEXT.{stream}.{name}"),
        r#"{"batch":1,"expires":2000000000}"#,
    )
    .await?;
    assert_eq!(message.status, None, "{message:?}");
    Ok(async_nats::jetstream::Message {
        message,
        context: async_nats::jetstream::new(client.clone()),
    })
}

/// What the first phase of tests/live/run.py publishes, once: one record and a revocation per environment and generation.
/// Every later phase reads these same messages, so a phase that sees them proves the streams survived each restart.
const RECORD_SEQUENCE: u64 = 1;

fn notices() -> [(String, u64, Vec<u64>); 3] {
    [
        ("a".to_owned(), 1, vec![11]),
        ("a.1".to_owned(), 2, vec![22]),
        ("é".repeat(255), 3, vec![33]),
    ]
}

async fn denied(
    errors: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    subject: &str,
) -> Result<(), NatsError> {
    let denial = tokio::time::timeout(std::time::Duration::from_secs(3), errors.recv())
        .await?
        .expect("broker denial");
    assert!(denial.contains(subject), "{denial}");
    Ok(())
}

#[test]
#[ignore = "requires the isolated Gateway and nats-server started by tests/live/run.py"]
fn websocket_replay() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("NATS_TEST_DIR")?);
            let mut first = NatsClient::new(connection(&dir, None).await?.0)
                .events()
                .await?;
            let mut second = NatsClient::new(connection(&dir, None).await?.0)
                .events()
                .await?;
            let first = first.next().await?.expect("record").0;
            let second = second.next().await?.expect("independent record").0;
            assert_eq!(first, second);
            assert_eq!(first.sequence, RECORD_SEQUENCE, "the retained record");
            let legacy =
                legacy_pull(&connection(&dir, None).await?.0, "c", "EVENTS", "events").await?;
            let event: EventEnvelope = serde_json::from_slice(&legacy.payload)?;
            assert_eq!(event, first.event);
            assert_eq!(legacy.info()?.stream_sequence, first.sequence);
            for (env, generation, edges) in notices() {
                let env = env.as_str();
                let client = NatsClient::new(connection(&dir, Some((env, generation))).await?.0);
                let mut notices = client.revocations(&env.parse()?, generation).await?;
                let notice = notices.next().await?.expect("revocation").0;
                assert_eq!(notice.environment_id.as_str(), env);
                assert_eq!(notice.generation, generation);
                assert_eq!(notice.edge_ids, edges);
                let scope = orbit_nats::subjects::target_revoked(&env.parse()?, generation);
                let (legacy, _) = connection(&dir, Some((env, generation))).await?;
                let legacy = legacy_pull(&legacy, "t", "TARGET_NOTICES", &scope).await?;
                let legacy: AuthorityRevokedNotice = serde_json::from_slice(&legacy.payload)?;
                assert_eq!(legacy, notice);
            }
            Ok::<(), NatsError>(())
        })
        .expect("live NATS verification");
}

/// `conn-server 0.6.6` alone, on `relay.*`: run.py runs it in every phase of the upgrade and the rollback, whatever the
/// Gateway and `nats-server` configuration.
#[test]
#[ignore = "requires the isolated Gateway and nats-server started by tests/live/run.py"]
fn legacy_replay() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("NATS_TEST_DIR")?);
            let record =
                legacy_pull(&connection(&dir, None).await?.0, "c", "EVENTS", "events").await?;
            assert_eq!(
                record.info()?.stream_sequence,
                RECORD_SEQUENCE,
                "the retained record"
            );
            let event: EventEnvelope = serde_json::from_slice(&record.payload)?;
            let event = serde_json::to_value(event)?;
            assert_eq!(event["type"], "node.updated", "{event}");
            assert_eq!(event["id"], 7, "{event}");
            for (env, generation, edges) in notices() {
                let scope = orbit_nats::subjects::target_revoked(&env.parse()?, generation);
                let (client, _) = connection(&dir, Some((&env, generation))).await?;
                let notice = legacy_pull(&client, "t", "TARGET_NOTICES", &scope).await?;
                let notice: AuthorityRevokedNotice = serde_json::from_slice(&notice.payload)?;
                assert_eq!(notice.environment_id.as_str(), env);
                assert_eq!(notice.generation, generation);
                assert_eq!(notice.edge_ids, edges);
            }
            Ok::<(), NatsError>(())
        })
        .expect("conn-server 0.6.6 replay");
}

/// The previous Gateway's provisioner right after nats-server restarted under it. Its first open either reaches the request
/// socket the restart closed and answers `{}`, or, once its 10 idle seconds have passed, pings, replaces that socket and
/// opens the consumer. run.py then runs [`legacy_replay`], whose opens must all succeed.
#[test]
#[ignore = "requires step 6 of tests/live/run.py"]
fn previous_release_first_open_after_restart() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("NATS_TEST_DIR")?);
            let (client, _) = connection(&dir, None).await?;
            let name = consumer_name(&client, "c");
            let request = async_nats::Request::new()
                .inbox(format!("_INBOX.{name}.{}", client.new_inbox()))
                .payload("".into())
                .timeout(Some(std::time::Duration::from_secs(5)));
            let reply = client
                .send_request(format!("relay.open.EVENTS.{name}.events"), request)
                .await?;
            let reply: serde_json::Value = serde_json::from_slice(&reply.payload)?;
            let refused = reply == serde_json::json!({});
            assert!(
                refused || reply == serde_json::json!({ "name": name }),
                "neither a refusal nor this consumer: {reply}"
            );
            println!(
                "previous release, first open after the restart: {}",
                if refused {
                    "refused once"
                } else {
                    "opened after its idle ping"
                }
            );
            Ok::<(), NatsError>(())
        })
        .expect("the previous Gateway's first open after a restart");
}

#[test]
#[ignore = "requires tests/live/run.py"]
fn broker_enforces_connection_and_target_permissions() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("NATS_TEST_DIR")?);
            let (first, _) = connection(&dir, None).await?;
            let (second, mut errors) = connection(&dir, None).await?;
            let other = consumer_name(&first, "c");
            let other_inbox = format!("_INBOX.{other}.probe");
            let _subscription = second.subscribe(other_inbox.clone()).await?;
            denied(&mut errors, &other_inbox).await?;
            // Another connection's consumer, on either prefix.
            for prefix in PREFIXES {
                for operation in ["INFO", "MSG.NEXT"] {
                    let subject = format!("{prefix}.{operation}.EVENTS.{other}");
                    second.publish(subject.clone(), "".into()).await?;
                    denied(&mut errors, &subject).await?;
                }
                let subject = format!("{prefix}.open.EVENTS.{other}.events");
                second.publish(subject.clone(), "".into()).await?;
                denied(&mut errors, &subject).await?;
            }
            let (target, mut errors) = connection(&dir, Some(("a", 1))).await?;
            let name = consumer_name(&target, "t");
            for prefix in PREFIXES {
                // Another environment or generation's notices.
                for (environment, generation) in [("a.1", 1), ("a", 2)] {
                    let scope =
                        orbit_nats::subjects::target_revoked(&environment.parse()?, generation);
                    let subject = format!("{prefix}.open.TARGET_NOTICES.{name}.{scope}");
                    target.publish(subject.clone(), "".into()).await?;
                    denied(&mut errors, &subject).await?;
                }
                // A target's credential never opens the record stream.
                for subject in [
                    format!("{prefix}.open.EVENTS.{name}.events"),
                    format!("{prefix}.MSG.NEXT.EVENTS.{name}"),
                ] {
                    target.publish(subject.clone(), "".into()).await?;
                    denied(&mut errors, &subject).await?;
                }
            }
            Ok::<(), NatsError>(())
        })
        .expect("live NATS verification");
}

#[test]
#[ignore = "requires the legacy signer phase of tests/live/run.py"]
fn rollback_rejects_legacy_issuer() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(async {
            let dir = std::path::PathBuf::from(std::env::var("NATS_TEST_DIR")?);
            let error = connection(&dir, None).await.expect_err("rollback admitted");
            assert!(
                error.to_string().to_lowercase().contains("authorization"),
                "{error}"
            );
            Ok::<(), NatsError>(())
        })
        .expect("legacy signer rejected");
}
