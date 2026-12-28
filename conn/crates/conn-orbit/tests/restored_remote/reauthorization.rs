//! A restored Orbit remote, kept alive by Orbit's reauthorization policy on Tokio's paused clock.
//!
//! The policy is the one Desktop's linked environments follow (`connect_linked` and
//! `repair_linked_environment` in `conn-app`): connect with the held session's bearer and
//! `stop_on_auth_rejection`; when Conn Server refuses that bearer (a 401/403 handshake or a
//! `1008 access revoked` close), read the held session from the Hub again and connect with what
//! it returns. When the Hub itself refuses (`403 node_access.required`), access is withdrawn:
//! nothing more is attempted until a fresh authorization starts a new hold.
//!
//! The Hub is a scripted [`HubTransport`] behind the real [`OrbitFleetClient`] held-session
//! read, and Conn Server is the scripted fake from `conn-client`'s tests. Both run on one
//! current-thread runtime, so "no further attempt" is checked across ten minutes of fake time.
#![expect(
    clippy::expect_used,
    reason = "test setup panics when the fake Hub or Conn Server misbehaves"
)]

#[path = "../../../conn-client/tests/support/conn_server.rs"]
mod conn_server;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use conn_client::{
    AUTH_REJECTED_MESSAGE, ClientError, ClientEvent, Connection, ConnectionStatus, Credential,
    ProtocolPreference, ServerConfig, StartOptions,
};
use conn_orbit::fleet::OrbitFleetClient;
use conn_orbit::hub::{BoxFuture, HubError, HubRequest, HubResponse, HubTransport};
use conn_orbit::{HeldSessionError, HeldSessionRequest};
use conn_server::{ACCESS_REVOKED, ConnServer, NODE_ACCESS_REQUIRED, PROBE, UNAUTHORIZED, Visit};
use serde_json::json;
use tokio::sync::mpsc;

const ENV: &str = "env-remote";
const SESSION: &str = "/environments/env-remote/session";
/// Longer than any reconnect backoff many times over.
const QUIET: Duration = Duration::from_secs(600);
const DISPATCH: &str = "orchestration.dispatchCommand";

/// What the Hub answers to a held-session read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grant {
    /// A fresh bearer for each read: `bearer-1`, `bearer-2`, …
    Valid,
    /// `403 node_access.required`.
    Withdrawn,
}

struct Hub {
    conn_server: url::Url,
    grant: Mutex<Grant>,
    reads: AtomicUsize,
}

impl Hub {
    fn new(conn_server: &ConnServer) -> Arc<Self> {
        Arc::new(Self {
            conn_server: conn_server.url.clone(),
            grant: Mutex::new(Grant::Valid),
            reads: AtomicUsize::new(0),
        })
    }

    fn set(&self, grant: Grant) {
        *self.grant.lock().expect("grant") = grant;
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl HubTransport for Hub {
    fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
        assert_eq!(request.path, SESSION, "only the held session is read");
        let read = self.reads.fetch_add(1, Ordering::SeqCst) + 1;
        let grant = *self.grant.lock().expect("grant");
        let (status, body) = match grant {
            Grant::Valid => (
                200,
                json!({"data": {
                    "environment_id": ENV, "url": self.conn_server.as_str(), "token_type": "Bearer",
                    "access_token": format!("bearer-{read}"), "expires_at": null
                }}),
            ),
            Grant::Withdrawn => (
                403,
                json!({"error": {"code": "node_access.required", "message": "Node access is required."}}),
            ),
        };
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(HubResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

/// What the policy reports to the test.
#[derive(Debug)]
enum Report {
    /// A session is open on this connection.
    Connected(Connection),
    /// Conn Server refused the session's bearer; the policy reads the held session again.
    Reauthorizing,
}

/// Orbit's reauthorization policy for one remote (see the module docs). Returns the Hub's
/// refusal that ended it; until then it holds a connection open or is getting a new bearer.
async fn hold_remote(
    fleet: OrbitFleetClient,
    reports: mpsc::UnboundedSender<Report>,
) -> HeldSessionError {
    loop {
        let session = match fleet.read_held_session(&HeldSessionRequest::new(ENV)).await {
            Ok(session) => session,
            Err(refused) => return refused,
        };
        let (conn, mut events) = Connection::start_with_options(
            ServerConfig {
                http_base_url: session.url.clone(),
                credential: Credential::Bearer(session.access_token.clone()),
            },
            &tokio::runtime::Handle::current(),
            StartOptions {
                stop_on_auth_rejection: true,
                protocol: ProtocolPreference::JsonWsV2,
                ..StartOptions::default()
            },
        );
        // Drops, restarts and refused retries stay inside the connection; only a stop ends it.
        while let Some(event) = events.recv().await {
            match event {
                ClientEvent::Status(ConnectionStatus::Connected) => {
                    let _ = reports.send(Report::Connected(conn.clone()));
                }
                ClientEvent::Status(ConnectionStatus::Failed(message)) => {
                    assert_eq!(message, AUTH_REJECTED_MESSAGE, "only a rejection stops it");
                    assert!(
                        conn.auth_rejected(),
                        "the connection recorded the rejection"
                    );
                    break;
                }
                _ => {}
            }
        }
        let _ = reports.send(Report::Reauthorizing);
    }
}

struct Remote {
    hub: Arc<Hub>,
    conn_server: ConnServer,
    reports: mpsc::UnboundedReceiver<Report>,
    policy: tokio::task::JoinHandle<HeldSessionError>,
}

impl Remote {
    async fn start(script: impl IntoIterator<Item = Visit>) -> Self {
        let conn_server = ConnServer::start(script).await;
        let hub = Hub::new(&conn_server);
        let fleet = OrbitFleetClient::new(Arc::clone(&hub) as Arc<dyn HubTransport>);
        let (tx, reports) = mpsc::unbounded_channel();
        let policy = tokio::spawn(hold_remote(fleet, tx));
        Self {
            hub,
            conn_server,
            reports,
            policy,
        }
    }

    async fn next(&mut self) -> Report {
        tokio::time::timeout(Duration::from_secs(120), self.reports.recv())
            .await
            .expect("the policy reports")
            .expect("the policy runs")
    }

    async fn connected(&mut self) -> Connection {
        loop {
            if let Report::Connected(conn) = self.next().await {
                return conn;
            }
        }
    }

    async fn reauthorizing(&mut self) {
        loop {
            match self.next().await {
                Report::Reauthorizing => return,
                Report::Connected(_) => {}
            }
        }
    }

    /// The policy ended on the Hub's refusal; then fake time passes without a single request to
    /// the Hub or Conn Server.
    async fn ends_withdrawn(self) -> (Arc<Hub>, ConnServer) {
        let refused = tokio::time::timeout(Duration::from_secs(120), self.policy)
            .await
            .expect("the policy ends")
            .expect("joins");
        assert_eq!(
            refused.code(),
            "node_access.required",
            "the Hub withdrew access"
        );
        assert_eq!(refused.status(), Some(403), "the Hub answered 403");
        let (reads, visits) = (self.hub.reads(), self.conn_server.visits());
        tokio::time::sleep(QUIET).await;
        assert_eq!(
            self.hub.reads(),
            reads,
            "no held-session read after withdrawal"
        );
        assert_eq!(
            self.conn_server.visits(),
            visits,
            "no connection attempt after withdrawal"
        );
        (self.hub, self.conn_server)
    }
}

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

#[tokio::test(start_paused = true)]
async fn repeated_401s_recover_while_the_hub_still_authorizes() {
    let mut remote = Remote::start([UNAUTHORIZED, UNAUTHORIZED, UNAUTHORIZED, Visit::Serve]).await;
    let conn = remote.connected().await;
    assert!(
        conn.call_json(PROBE, json!({})).await.is_ok(),
        "the recovered session answers"
    );
    assert_eq!(
        remote.conn_server.bearers(),
        ["bearer-1", "bearer-2", "bearer-3", "bearer-4"],
        "each refused bearer is replaced by a fresh held session, without any manual step"
    );
    assert_eq!(remote.hub.reads(), 4);
    assert!(!remote.policy.is_finished(), "the remote stays held");
    remote.policy.abort();
}

#[tokio::test(start_paused = true)]
async fn access_revoked_on_a_live_session_ends_the_remote_until_reauthorized() {
    let mut remote = Remote::start([ACCESS_REVOKED]).await;
    let conn = remote.connected().await;
    // The Hub withdraws access; Conn Server closes the open session.
    remote.hub.set(Grant::Withdrawn);
    let in_flight = dispatch(&conn);
    remote.reauthorizing().await;
    assert!(
        matches!(in_flight.await.expect("joins"), Err(ClientError::Auth(_))),
        "the send in flight is dropped, not resent"
    );
    let (hub, conn_server) = remote.ends_withdrawn().await;
    assert_eq!((hub.reads(), conn_server.visits()), (2, 1));

    // A fresh authorization starts a new hold, which connects again.
    hub.set(Grant::Valid);
    conn_server.then([Visit::Serve]);
    let fleet = OrbitFleetClient::new(Arc::clone(&hub) as Arc<dyn HubTransport>);
    let (tx, mut reports) = mpsc::unbounded_channel();
    let policy = tokio::spawn(hold_remote(fleet, tx));
    let Some(Report::Connected(conn)) = reports.recv().await else {
        panic!("the new hold connects");
    };
    assert!(conn.call_json(PROBE, json!({})).await.is_ok());
    policy.abort();
}

#[tokio::test(start_paused = true)]
async fn node_access_required_during_retry_backoff_ends_the_remote() {
    // The network drops; access is withdrawn while the client waits to retry. Conn Server refuses
    // the retry with 403, and the Hub refuses the new hold.
    let mut remote =
        Remote::start([Visit::DropOnRequest, NODE_ACCESS_REQUIRED, Visit::Serve]).await;
    let conn = remote.connected().await;
    remote.hub.set(Grant::Withdrawn);
    let in_flight = dispatch(&conn);
    remote.reauthorizing().await;
    assert!(
        matches!(in_flight.await.expect("joins"), Err(ClientError::Auth(_))),
        "the send in flight is dropped, not resent"
    );
    let (_, conn_server) = remote.ends_withdrawn().await;
    assert_eq!(
        conn_server.visits(),
        2,
        "the scheduled retry was the last attempt"
    );
    assert_eq!(conn_server.answered(), 0);
}

#[tokio::test(start_paused = true)]
async fn drops_and_restarts_recover_without_a_new_hold() {
    let mut remote = Remote::start([
        Visit::DropOnRequest,
        Visit::Refuse(503, "conn_server.starting"),
        conn_server::SERVICE_RESTART,
        Visit::Serve,
    ])
    .await;
    let conn = remote.connected().await;
    assert!(
        dispatch(&conn).await.expect("joins").is_ok(),
        "the send survives the drop and the restart"
    );
    assert_eq!(remote.hub.reads(), 1, "the bearer was never refused");
    assert_eq!(remote.conn_server.visits(), 4);
    assert_eq!(remote.conn_server.bearers(), vec!["bearer-1"; 4]);
    assert!(!conn.auth_rejected());
    remote.policy.abort();
}
