use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use conn_client::{
    ClientEvent, Connection, ConnectionStatus, Credential, ProtocolPreference, ServerConfig,
    StartOptions, TransportKind,
};
use conn_contract::OrchestrationV2ShellStreamItem;
use serde_json::json;

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn init_temp_git_repo(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let run_git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let status = Command::new("git")
            .args([
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "conn-client-test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "conn-client-test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(format!("git {:?} exited with {status}", args).into());
        }
        Ok(())
    };

    run_git(&["init", "-q", "-b", "main"])?;
    std::fs::write(dir.join("README.md"), "hello conn-client\n")?;
    run_git(&["add", "."])?;
    run_git(&["commit", "-qm", "initial commit"])?;
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test uses assert! for diffs while propagating setup errors with ?"
)]
async fn connects_to_live_conn_server_and_receives_shell_snapshot()
-> Result<(), Box<dyn std::error::Error>> {
    let Ok(server_bin) = std::env::var("CONN_SERVER_BIN") else {
        return Ok(());
    };

    let state_dir = tempfile::tempdir()?;
    let project_dir = tempfile::tempdir()?;
    init_temp_git_repo(project_dir.path())?;
    let project_canonical = std::fs::canonicalize(project_dir.path())?;

    let mut child = Command::new(&server_bin)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--state-dir")
        .arg(state_dir.path())
        // The bare form offers its folder as the project.
        .arg(&project_canonical)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout = child
        .stdout
        .take()
        .ok_or("failed to capture conn-server stdout")?;
    let _guard = ChildGuard(child);

    let (url_tx, url_rx) = std_mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(rest) = line.split("pairingUrl:").nth(1) {
                let candidate = rest.split_whitespace().next().unwrap_or("");
                if !candidate.is_empty() {
                    let _ = url_tx.send(candidate.to_owned());
                    break;
                }
            }
        }
    });

    let pairing_url_str = url_rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|err| format!("timed out waiting for pairingUrl from conn-server: {err}"))?;
    let pairing_url = url::Url::parse(&pairing_url_str)?;
    let code = pairing_url
        .fragment()
        .and_then(|frag| frag.strip_prefix("token="))
        .ok_or("pairingUrl missing #token= fragment")?
        .to_owned();
    let http_base_url = url::Url::parse(&pairing_url.origin().ascii_serialization())?;

    let config = ServerConfig {
        http_base_url,
        credential: Credential::PairingCode(code),
    };
    let (conn, mut events) = Connection::start(config, &tokio::runtime::Handle::current());
    conn.subscribe_shell();

    let mut bearer_issued = false;
    let mut connected = false;
    let mut snapshot_has_project = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline && !snapshot_has_project {
        let Some(event) = tokio::time::timeout(Duration::from_secs(5), events.recv()).await? else {
            return Err("event channel closed unexpectedly".into());
        };
        match event {
            ClientEvent::BearerIssued(token) => {
                assert!(
                    !token.is_empty(),
                    "BearerIssued must carry a non-empty access token"
                );
                bearer_issued = true;
            }
            ClientEvent::Status(ConnectionStatus::Connected) => {
                connected = true;
            }
            ClientEvent::Status(ConnectionStatus::Failed(reason)) => {
                return Err(format!("connection failed: {reason}").into());
            }
            ClientEvent::Shell(OrchestrationV2ShellStreamItem::Snapshot(snap)) => {
                let want = project_canonical.to_string_lossy();
                snapshot_has_project = snap
                    .snapshot
                    .projects
                    .iter()
                    .any(|p| p.workspace_root == want.as_ref());
            }
            _ => {}
        }
    }

    assert!(
        bearer_issued,
        "pairing code exchange must emit ClientEvent::BearerIssued"
    );
    assert!(connected, "client must reach ConnectionStatus::Connected");
    assert!(
        snapshot_has_project,
        "subscribeShell snapshot must include the temporary git project"
    );

    let server_config = conn.call_json("server.getConfig", json!({})).await?;
    assert!(
        server_config.is_object(),
        "server.getConfig must return a JSON object, got {server_config}"
    );

    conn.close();
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic_in_result_fn,
    reason = "test uses assert! for diffs while propagating setup errors with ?"
)]
async fn connects_to_live_conn_server_over_binary_ws_v3_and_quic()
-> Result<(), Box<dyn std::error::Error>> {
    let Ok(server_bin) = std::env::var("CONN_SERVER_BIN") else {
        return Ok(());
    };

    let state_dir = tempfile::tempdir()?;
    let project_dir = tempfile::tempdir()?;
    init_temp_git_repo(project_dir.path())?;
    let project_canonical = std::fs::canonicalize(project_dir.path())?;

    let mut child = Command::new(&server_bin)
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--state-dir")
        .arg(state_dir.path())
        // The bare form offers its folder as the project.
        .arg(&project_canonical)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdout = child
        .stdout
        .take()
        .ok_or("failed to capture conn-server stdout")?;
    let _guard = ChildGuard(child);

    let (url_tx, url_rx) = std_mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(rest) = line.split("pairingUrl:").nth(1) {
                let candidate = rest.split_whitespace().next().unwrap_or("");
                if !candidate.is_empty() {
                    let _ = url_tx.send(candidate.to_owned());
                    break;
                }
            }
        }
    });

    let pairing_url_str = url_rx
        .recv_timeout(Duration::from_secs(20))
        .map_err(|err| format!("timed out waiting for pairingUrl from conn-server: {err}"))?;
    let pairing_url = url::Url::parse(&pairing_url_str)?;
    let code = pairing_url
        .fragment()
        .and_then(|frag| frag.strip_prefix("token="))
        .ok_or("pairingUrl missing #token= fragment")?
        .to_owned();
    let http_base_url = url::Url::parse(&pairing_url.origin().ascii_serialization())?;

    // 1. Pair and connect over cert-pinned QUIC (3 streams).
    let (quic_conn, mut quic_events) = Connection::start_with_options(
        ServerConfig {
            http_base_url: http_base_url.clone(),
            credential: Credential::PairingCode(code),
        },
        &tokio::runtime::Handle::current(),
        StartOptions {
            protocol: ProtocolPreference::QuicThenBinaryWsV3,
            ..StartOptions::default()
        },
    );
    quic_conn.subscribe_shell();

    let mut bearer_token = None;
    let mut quic_connected = false;
    let mut quic_snapshot = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline && (!quic_snapshot || bearer_token.is_none()) {
        let Some(event) = tokio::time::timeout(Duration::from_secs(5), quic_events.recv()).await?
        else {
            return Err("quic event channel closed unexpectedly".into());
        };
        match event {
            ClientEvent::BearerIssued(tok) => bearer_token = Some(tok),
            ClientEvent::Status(ConnectionStatus::Connected) => quic_connected = true,
            ClientEvent::Status(ConnectionStatus::Failed(reason)) => {
                return Err(format!("quic connection failed: {reason}").into());
            }
            ClientEvent::Shell(OrchestrationV2ShellStreamItem::Snapshot(_)) => {
                quic_snapshot = true;
            }
            _ => {}
        }
    }
    assert!(
        quic_connected,
        "QUIC client must connect to live conn-server"
    );
    assert_eq!(
        quic_conn.active_transport(),
        TransportKind::QuicV3,
        "live conn-server with QUIC discovery must negotiate TransportKind::QuicV3"
    );
    assert!(quic_snapshot, "QUIC client must receive shell snapshot");
    let cfg = quic_conn.call_json("server.getConfig", json!({})).await?;
    assert!(cfg.is_object(), "QUIC server.getConfig must return object");
    quic_conn.close();

    // 2. Reuse the paired bearer token over Binary WS v3 (`orchestrationProtocol=3`).
    let bearer = bearer_token.ok_or("pairing exchange did not issue bearer token")?;
    let (v3_conn, mut v3_events) = Connection::start_with_options(
        ServerConfig {
            http_base_url,
            credential: Credential::Bearer(bearer),
        },
        &tokio::runtime::Handle::current(),
        StartOptions {
            protocol: ProtocolPreference::BinaryWsV3,
            ..StartOptions::default()
        },
    );
    v3_conn.subscribe_shell();
    let mut v3_connected = false;
    let mut v3_snapshot = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline && !v3_snapshot {
        let Some(event) = tokio::time::timeout(Duration::from_secs(5), v3_events.recv()).await?
        else {
            return Err("ws v3 event channel closed unexpectedly".into());
        };
        match event {
            ClientEvent::Status(ConnectionStatus::Connected) => v3_connected = true,
            ClientEvent::Status(ConnectionStatus::Failed(reason)) => {
                return Err(format!("ws v3 connection failed: {reason}").into());
            }
            ClientEvent::Shell(OrchestrationV2ShellStreamItem::Snapshot(_)) => {
                v3_snapshot = true;
            }
            _ => {}
        }
    }
    assert!(
        v3_connected,
        "WS v3 client must connect to live conn-server"
    );
    assert_eq!(
        v3_conn.active_transport(),
        TransportKind::WebSocketBinaryV3,
        "WS v3 client must report TransportKind::WebSocketBinaryV3"
    );
    assert!(v3_snapshot, "WS v3 client must receive shell snapshot");
    let cfg_v3 = v3_conn.call_json("server.getConfig", json!({})).await?;
    assert!(
        cfg_v3.is_object(),
        "WS v3 server.getConfig must return object"
    );
    v3_conn.close();

    Ok(())
}
