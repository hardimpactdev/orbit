//! A server that refuses the WebSocket handshake with 401: the default keeps retrying, and
//! `stop_on_auth_rejection` ends the connection with `Failed`. With `expected_environment`, the
//! bearer goes only to a server whose descriptor names that environment.
#![expect(
    clippy::expect_used,
    reason = "test setup panics when the local socket can't be set up"
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use conn_client::environments::{EnvironmentSet, EnvironmentTarget};
use conn_client::{
    AUTH_REJECTED_MESSAGE, ClientEvent, Connection, ConnectionStatus, Credential, ServerConfig,
    StartOptions,
};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

async fn refusing_server() -> url::Url {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let _ = tcp.read(&mut buf).await;
            let _ = tcp
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });
    url::Url::parse(&format!("http://{addr}")).expect("url")
}

async fn next_status(events: &mut mpsc::Receiver<ClientEvent>) -> ConnectionStatus {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("a status arrives")
            .expect("events stay open");
        if let ClientEvent::Status(status) = event
            && status != ConnectionStatus::Connecting
        {
            return status;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_401_stops_only_when_asked() {
    let rt = tokio::runtime::Handle::current();
    let config = |url: url::Url| ServerConfig {
        http_base_url: url,
        credential: Credential::Bearer("revoked".to_owned()),
    };

    let (default, mut events) = Connection::start(config(refusing_server().await), &rt);
    assert!(
        matches!(
            next_status(&mut events).await,
            ConnectionStatus::Reconnecting { .. }
        ),
        "by default a 401 is retried"
    );
    assert!(default.auth_rejected(), "the rejection is still recorded");
    default.close();

    let (stopping, mut events) = Connection::start_with_options(
        config(refusing_server().await),
        &rt,
        StartOptions {
            stop_on_auth_rejection: true,
            ..StartOptions::default()
        },
    );
    assert_eq!(
        next_status(&mut events).await,
        ConnectionStatus::Failed(AUTH_REJECTED_MESSAGE.to_owned()),
        "with the option a 401 ends the connection with AUTH_REJECTED_MESSAGE"
    );
    assert!(stopping.auth_rejected(), "the rejection is recorded");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_set_stops_on_auth_rejection_when_requested() {
    let rt = tokio::runtime::Handle::current();
    let (mut set, mut events) = EnvironmentSet::new(&rt);
    let url = refusing_server().await;
    set.connect_with_options(
        EnvironmentTarget {
            environment_id: "env-auth".to_owned(),
            label: "env-auth".to_owned(),
            config: ServerConfig {
                http_base_url: url,
                credential: Credential::Bearer("revoked".to_owned()),
            },
        },
        StartOptions {
            stop_on_auth_rejection: true,
            ..StartOptions::default()
        },
    );

    let failed = loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .expect("an event arrives")
            .expect("events stay open");
        assert_eq!(ev.environment_id, "env-auth");
        if let ClientEvent::Status(status) = ev.event
            && status != ConnectionStatus::Connecting
        {
            break status;
        }
    };
    assert_eq!(
        failed,
        ConnectionStatus::Failed(AUTH_REJECTED_MESSAGE.to_owned())
    );
    assert!(
        set.connection("env-auth")
            .expect("connection is held")
            .auth_rejected(),
        "the rejection is recorded on the linked connection"
    );
}

/// Answers the environment descriptor with `env`, and anything else with 401. Records whether
/// any request carried an `Authorization` header.
async fn server_named(env: &'static str) -> (url::Url, std::sync::Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let saw_bearer = std::sync::Arc::new(AtomicBool::new(false));
    let seen = std::sync::Arc::clone(&saw_bearer);
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let mut buf = [0u8; 4096];
            let n = tcp.read(&mut buf).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if head.contains("\r\nauthorization:") {
                seen.store(true, Ordering::SeqCst);
            }
            let reply = if head.starts_with("get /.well-known/conn/environment") {
                let body = format!(r#"{{"environmentId":"{env}"}}"#);
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            } else {
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_owned()
            };
            let _ = tcp.write_all(reply.as_bytes()).await;
        }
    });
    (
        url::Url::parse(&format!("http://{addr}")).expect("url"),
        saw_bearer,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_bearer_goes_only_to_the_expected_environment() {
    let rt = tokio::runtime::Handle::current();
    let start = |url: url::Url| {
        Connection::start_with_options(
            ServerConfig {
                http_base_url: url,
                credential: Credential::Bearer("saved-bearer".to_owned()),
            },
            &rt,
            StartOptions {
                stop_on_auth_rejection: true,
                expected_environment: Some("env-a".to_owned()),
                ..StartOptions::default()
            },
        )
    };

    // B answers at A's address: the connection stops and B never sees the bearer.
    let (url, saw_bearer) = server_named("env-b").await;
    let (conn, mut events) = start(url);
    assert!(
        matches!(next_status(&mut events).await, ConnectionStatus::Failed(_)),
        "another environment stops the connection"
    );
    assert_eq!(
        conn.identity_mismatch().as_deref(),
        Some("env-b"),
        "it says who answered"
    );
    assert!(
        !saw_bearer.load(Ordering::SeqCst),
        "no request to B carried an Authorization header"
    );

    // A answers: only then does the handshake carry the bearer.
    let (url, saw_bearer) = server_named("env-a").await;
    let (conn, mut events) = start(url);
    let _ = next_status(&mut events).await;
    assert!(
        saw_bearer.load(Ordering::SeqCst),
        "the matching environment gets the handshake with the bearer"
    );
    assert_eq!(conn.identity_mismatch(), None, "no mismatch");
    conn.close();
}

// Withdrawal on Tokio's paused clock, against a scripted fake Conn Server ([`conn_server`]). Each test
// runs on one current-thread runtime, so the Conn Server, the client and the clock move in a fixed
// order, and "no further attempt" is checked across ten minutes of fake time.

#[path = "support/conn_server.rs"]
mod conn_server;

use conn_client::{ClientError, ProtocolPreference};
use conn_server::{ACCESS_REVOKED, ConnServer, NODE_ACCESS_REQUIRED, PROBE, UNAUTHORIZED, Visit};
use serde_json::json;

/// Longer than any reconnect backoff many times over.
const QUIET: Duration = Duration::from_secs(600);
const DISPATCH: &str = "orchestration.dispatchCommand";

/// The options Orbit connections use (`connect_linked` on Desktop, `orbit_server_id` on iPhone),
/// on the JSON transport the fake Conn Server speaks.
fn orbit_options() -> StartOptions {
    StartOptions {
        stop_on_auth_rejection: true,
        protocol: ProtocolPreference::JsonWsV2,
        ..StartOptions::default()
    }
}

fn start(
    conn_server: &ConnServer,
    bearer: &str,
    options: StartOptions,
) -> (Connection, mpsc::Receiver<ClientEvent>) {
    Connection::start_with_options(
        ServerConfig {
            http_base_url: conn_server.url.clone(),
            credential: Credential::Bearer(bearer.to_owned()),
        },
        &tokio::runtime::Handle::current(),
        options,
    )
}

/// The next status that matches `want`, skipping the rest.
async fn status_until(
    events: &mut mpsc::Receiver<ClientEvent>,
    want: impl Fn(&ConnectionStatus) -> bool,
) -> ConnectionStatus {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(120), events.recv())
            .await
            .expect("a status arrives")
            .expect("events stay open");
        if let ClientEvent::Status(status) = event
            && want(&status)
        {
            return status;
        }
    }
}

fn connected(status: &ConnectionStatus) -> bool {
    *status == ConnectionStatus::Connected
}

fn reconnecting(status: &ConnectionStatus) -> bool {
    matches!(status, ConnectionStatus::Reconnecting { .. })
}

fn failed(status: &ConnectionStatus) -> bool {
    matches!(status, ConnectionStatus::Failed(_))
}

/// A send the client may resend after a lost session (`dispatchCommand` with a `commandId`).
fn dispatch(conn: &Connection) -> tokio::task::JoinHandle<Result<serde_json::Value, ClientError>> {
    let conn = conn.clone();
    tokio::spawn(async move {
        conn.call_json(
            DISPATCH,
            json!({ "type": "message.dispatch", "commandId": "cmd-in-flight" }),
        )
        .await
    })
}

/// Lets fake time pass and checks the Conn Server saw no further connection.
async fn stays_quiet(conn_server: &ConnServer, visits: usize) {
    tokio::time::sleep(QUIET).await;
    assert_eq!(
        conn_server.visits(),
        visits,
        "no connection attempt in {QUIET:?} of fake time"
    );
}

#[tokio::test(start_paused = true)]
async fn access_revoked_close_ends_a_live_orbit_session_for_good() {
    let conn_server = ConnServer::start([ACCESS_REVOKED, Visit::Serve]).await;
    let (conn, mut events) = start(&conn_server, "bearer", orbit_options());
    status_until(&mut events, connected).await;

    // A resendable send is in flight when Conn Server withdraws access.
    let in_flight = dispatch(&conn);
    assert_eq!(
        status_until(&mut events, |s| !matches!(s, ConnectionStatus::Connecting)).await,
        ConnectionStatus::Failed(AUTH_REJECTED_MESSAGE.to_owned()),
        "1008 access revoked ends the connection like a refused handshake"
    );
    assert!(conn.auth_rejected(), "the rejection is recorded");
    assert!(
        matches!(
            in_flight.await.expect("joins"),
            Err(ClientError::Auth(message)) if message == AUTH_REJECTED_MESSAGE
        ),
        "the send in flight fails with the rejection instead of waiting for a resend"
    );
    stays_quiet(&conn_server, 1).await;
    assert_eq!(conn_server.left(), 1, "the next visit was never used");
    assert!(
        conn.call_json(PROBE, json!({})).await.is_err(),
        "a later call is not queued for a session that cannot come back"
    );
}

#[tokio::test(start_paused = true)]
async fn another_policy_close_is_an_ordinary_drop() {
    for close in [
        Visit::CloseOnRequest(1008, "message too big"),
        Visit::CloseOnRequest(1000, "access revoked"),
    ] {
        let conn_server = ConnServer::start([close.clone(), Visit::Serve]).await;
        let (conn, mut events) = start(&conn_server, "bearer", orbit_options());
        status_until(&mut events, connected).await;
        let in_flight = dispatch(&conn);
        status_until(&mut events, reconnecting).await;
        status_until(&mut events, connected).await;
        assert!(
            in_flight.await.expect("joins").is_ok(),
            "{close:?}: the send is resent on the next session and answered"
        );
        assert!(!conn.auth_rejected(), "{close:?} is not a rejection");
        assert_eq!(conn_server.visits(), 2);
        conn.close();
    }
}

#[tokio::test(start_paused = true)]
async fn without_the_option_access_revoked_is_recorded_and_retried() {
    let conn_server = ConnServer::start([ACCESS_REVOKED, Visit::Serve]).await;
    let (conn, mut events) = start(
        &conn_server,
        "bearer",
        StartOptions {
            protocol: ProtocolPreference::JsonWsV2,
            ..StartOptions::default()
        },
    );
    status_until(&mut events, connected).await;
    let in_flight = dispatch(&conn);
    status_until(&mut events, reconnecting).await;
    status_until(&mut events, connected).await;
    assert!(in_flight.await.expect("joins").is_ok());
    assert!(conn.auth_rejected(), "the revocation is still recorded");
    conn.close();
}

#[tokio::test(start_paused = true)]
async fn withdrawal_during_retry_backoff_stops_the_retries() {
    // The network drops; Hub withdraws access while the client waits to retry. Withdrawal shows
    // up as a 403 handshake, or as a 1008 close on the session the retry opens.
    for withdrawn in [NODE_ACCESS_REQUIRED, ACCESS_REVOKED] {
        let conn_server =
            ConnServer::start([Visit::DropOnRequest, withdrawn.clone(), Visit::Serve]).await;
        let (conn, mut events) = start(&conn_server, "bearer", orbit_options());
        status_until(&mut events, connected).await;
        // The resendable send is still in flight across the drop; on the 1008 session it is
        // the request that meets the close.
        let in_flight = dispatch(&conn);
        status_until(&mut events, reconnecting).await;
        assert_eq!(
            status_until(&mut events, failed).await,
            ConnectionStatus::Failed(AUTH_REJECTED_MESSAGE.to_owned()),
            "{withdrawn:?} ends the retries"
        );
        assert!(
            matches!(in_flight.await.expect("joins"), Err(ClientError::Auth(_))),
            "{withdrawn:?}: the send is dropped, not resent"
        );
        stays_quiet(&conn_server, 2).await;
        assert_eq!(
            conn_server.answered(),
            0,
            "nothing reached a session after withdrawal"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn repeated_401s_retry_until_the_conn_server_knows_the_bearer() {
    // Default client settings: Conn Server refuses a bearer it does not hold yet a few times, then
    // accepts it. No call to `reconnect()` is needed.
    let conn_server =
        ConnServer::start([UNAUTHORIZED, UNAUTHORIZED, UNAUTHORIZED, Visit::Serve]).await;
    let (conn, mut events) = start(
        &conn_server,
        "bearer",
        StartOptions {
            protocol: ProtocolPreference::JsonWsV2,
            ..StartOptions::default()
        },
    );
    status_until(&mut events, connected).await;
    assert!(
        conn.call_json(PROBE, json!({})).await.is_ok(),
        "the session answers"
    );
    assert_eq!(conn_server.visits(), 4);
    assert_eq!(conn_server.bearers(), vec!["bearer"; 4]);
    conn.close();
}
