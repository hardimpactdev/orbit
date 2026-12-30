//! `annotation.deliver` on a Mac: a clone's guest Conn Server through VMPal, and the Mac's own Conn Server.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use orbit_agent::conn_guest::host::{Account, Descriptor, HostConnServer, HostSystem, RunAs};
use orbit_agent::conn_guest::{GuestInstances, relay_args};
use orbit_agent::conn_relay::{Access, Relay};
use orbit_proto::rpc::AnnotationDeliver;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::vmpal::{CmdOutput, Host, HostSource, Ports, Reservation, VmGuest, VmpalCommand};
use super::host_annotation_session;

const TOKEN: &str = "fake-prompt-secret";
const INSTANCE: u64 = 7;

fn session_json() -> String {
    json!({"sessionId":"0b6f1f0e-3c2a-4b8e-9d4f-2a1b3c4d5e6f","token":TOKEN}).to_string()
}

fn delivery(instance_id: Option<u64>, environment: &str) -> AnnotationDeliver {
    AnnotationDeliver {
        instance_id,
        environment_id: environment.into(),
        thread_id: "t1".into(),
        annotation_id: 17,
        revision: 3,
    }
}

/// A Conn Server serving `env-1` that answers the delivery route with `status` and `body`.
async fn conn_server(status: StatusCode, body: Value) -> (u16, Arc<AtomicUsize>) {
    let posts = Arc::new(AtomicUsize::new(0));
    let count = posts.clone();
    let respond = move |headers: HeaderMap, Json(request): Json<Value>| async move {
        count.fetch_add(1, Ordering::SeqCst);
        assert_eq!(headers["authorization"], format!("Bearer {TOKEN}"));
        assert_eq!(
            request,
            json!({"environmentId":"env-1","threadId":"t1","annotationId":17,"revision":3})
        );
        (status, Json(body))
    };
    let router = Router::new()
        .route(
            "/.well-known/conn/environment",
            get(|| async { Json(json!({"environmentId":"env-1"})) }),
        )
        .route("/api/orbit/annotations/deliver", post(respond));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (port, posts)
}

/// VMPal as the Orbit Agent sees it: one clone in `state`, whose CLI issues a prompt session. Every run is recorded.
#[derive(Clone)]
struct Vmpal {
    state: &'static str,
    runs: Arc<Mutex<Vec<VmpalCommand>>>,
}

fn output(stdout: String) -> CmdOutput {
    CmdOutput {
        success: true,
        code: Some(0),
        stdout,
        ..CmdOutput::default()
    }
}

impl Host for Vmpal {
    fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
        self.runs.lock().unwrap().push(command.clone());
        match command {
            VmpalCommand::List => Ok(output(
                json!({"vms":[
                    {"name":"studio-vm","state":"stopped"},
                    {"name":format!("orbit-task-{INSTANCE}"),"state":self.state},
                ]})
                .to_string(),
            )),
            VmpalCommand::Exec { name, command, .. } => {
                assert_eq!(name, &format!("orbit-task-{INSTANCE}"));
                for arg in relay_args(Access::Prompt) {
                    assert!(command.iter().any(|a| a == arg));
                }
                assert!(command.iter().all(|arg| !arg.contains(TOKEN)));
                Ok(output(session_json()))
            }
            other => panic!("a delivery must not run {other:?}"),
        }
    }

    fn copy_in(&self, _: &str, _: &str, _: &[u8]) -> Result<CmdOutput, String> {
        unreachable!("a delivery copies no file")
    }
}

impl HostSource for Vmpal {
    fn host(&self) -> Result<Box<dyn Host>, String> {
        Ok(Box::new(self.clone()))
    }
}

struct Mac {
    relay: Relay<GuestInstances<VmGuest<Vmpal>>>,
    runs: Arc<Mutex<Vec<VmpalCommand>>>,
    _state: tempfile::TempDir,
}

/// The Mac relay over one clone in `state` whose forward reaches `port`.
fn mac(state: &'static str, port: u16) -> Mac {
    let dir = tempfile::tempdir().unwrap();
    let ports = Ports::new(dir.path());
    ports
        .reserve(
            INSTANCE,
            &Reservation {
                port,
                listen: Ipv4Addr::new(10, 66, 0, 2),
                environment: "env-1".into(),
                remote_control: None,
            },
        )
        .unwrap();
    let vmpal = Vmpal {
        state,
        runs: Arc::default(),
    };
    let runs = vmpal.runs.clone();
    let relay = Relay::new(
        GuestInstances::new(VmGuest::new(vmpal, ports)),
        super::vmpal::GUEST_CONN_WORKSPACE_ROOT,
    )
    .unwrap();
    Mac {
        relay,
        runs,
        _state: dir,
    }
}

/// The Mac's own Conn Server: a launchd agent of the primary user serving `env-1` on `port`, with no Instance facts.
struct HostMac {
    port: u16,
    host: &'static str,
}

impl HostSystem for HostMac {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        vec![Ok(Descriptor {
            source: PathBuf::from(
                "/Users/nick/Library/LaunchAgents/dev.hardimpact.conn.server.plist",
            ),
            program: vec![
                "/Applications/Conn Server.app/Contents/MacOS/conn-server".into(),
                "--state-dir".into(),
                "/Users/nick/.conn/userdata".into(),
                "--port".into(),
                self.port.to_string(),
                format!("--host={}", self.host),
            ],
            environment: Vec::new(),
            user: RunAs::Owner(Account {
                name: "nick".into(),
                uid: 501,
                gid: 20,
                home: PathBuf::from("/Users/nick"),
            }),
        })]
    }

    fn account(&self, name: &str) -> Result<Account, String> {
        Err(format!("no account {name}"))
    }

    fn executable(&self, _: &std::path::Path) -> bool {
        true
    }

    fn environment_id(&self, _: &std::path::Path) -> Result<Option<String>, String> {
        Ok(Some("env-1".into()))
    }
}

/// The host delivery the handler makes, with the Conn Server's CLI faked; `cli_runs` counts its runs.
fn host_prompt(
    port: u16,
    cli_runs: Arc<AtomicUsize>,
) -> impl FnOnce(&str) -> Result<orbit_agent::conn_relay::Session, String> + Send + 'static {
    move |environment| {
        let run = |conn_server: &HostConnServer, args: &[&str]| {
            cli_runs.fetch_add(1, Ordering::SeqCst);
            assert_eq!(conn_server.port, port);
            assert!(args.contains(&"orchestration:operate"));
            assert!(args.iter().all(|arg| !arg.contains(TOKEN)));
            Ok(Zeroizing::new(session_json()))
        };
        host_annotation_session(
            &HostMac {
                port,
                host: "0.0.0.0",
            },
            &run,
            |ip| Ok(ip.is_loopback()),
            environment,
        )
    }
}

fn no_host(_: &str) -> Result<orbit_agent::conn_relay::Session, String> {
    unreachable!("an Instance delivery never falls back to the host")
}

#[tokio::test]
async fn annotation_deliver_mac_clone_posts() {
    let (port, posts) = conn_server(StatusCode::OK, json!({"posted":true})).await;
    let mac = mac("running", port);
    let reply = mac
        .relay
        .annotation_deliver(delivery(Some(INSTANCE), "env-1"), no_host)
        .await
        .unwrap();
    assert!(reply.posted);
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    let runs = mac.runs.lock().unwrap();
    assert!(matches!(runs[0], VmpalCommand::List));
    assert!(matches!(runs[1], VmpalCommand::Exec { .. }));
}

#[tokio::test]
async fn annotation_deliver_mac_host_conn_server_without_instance_facts_posts() {
    let (port, posts) = conn_server(StatusCode::OK, json!({"posted":true})).await;
    // No clone is involved: VMPal is never asked.
    let mac = mac("running", 1024);
    let cli_runs = Arc::new(AtomicUsize::new(0));
    let reply = mac
        .relay
        .annotation_deliver(delivery(None, "env-1"), host_prompt(port, cli_runs.clone()))
        .await
        .unwrap();
    assert!(reply.posted);
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    assert_eq!(cli_runs.load(Ordering::SeqCst), 1);
    assert!(mac.runs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn annotation_deliver_mac_environment_mismatch_refused() {
    let (port, posts) = conn_server(StatusCode::OK, json!({"posted":true})).await;
    let mac = mac("running", port);
    let error = mac
        .relay
        .annotation_deliver(delivery(Some(INSTANCE), "env-2"), no_host)
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.environment_mismatch:"), "{error}");

    // The host Conn Server serves env-1 too: no session is issued for env-2.
    let cli_runs = Arc::new(AtomicUsize::new(0));
    let error = mac
        .relay
        .annotation_deliver(delivery(None, "env-2"), host_prompt(port, cli_runs.clone()))
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.environment_mismatch:"), "{error}");
    assert_eq!(cli_runs.load(Ordering::SeqCst), 0);
    assert_eq!(posts.load(Ordering::SeqCst), 0);
}

#[test]
fn annotation_deliver_mac_host_conn_server_uses_its_own_listen_address_only() {
    let runs = AtomicUsize::new(0);
    let run = |_: &HostConnServer, _: &[&str]| {
        runs.fetch_add(1, Ordering::SeqCst);
        Ok(Zeroizing::new(session_json()))
    };
    let session = |host, own: bool| {
        let mac = HostMac { port: 3773, host };
        host_annotation_session(&mac, &run, |ip| Ok(own && ip.to_string() == host), "env-1")
    };
    assert!(session("192.0.2.7", true).is_ok());
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    // Another machine's address, and one that is not an IPv4 address: no session is issued.
    for host in ["192.0.2.7", "mac.example"] {
        let error = session(host, false).err().unwrap();
        assert!(error.starts_with("conn.unavailable:"), "{error}");
    }
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn annotation_deliver_mac_missing_route_is_unavailable() {
    let (port, _) = conn_server(StatusCode::NOT_FOUND, json!({"error":"not found"})).await;
    let mac = mac("running", port);
    let error = mac
        .relay
        .annotation_deliver(delivery(Some(INSTANCE), "env-1"), no_host)
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.unavailable:"), "{error}");
    assert!(!error.contains(TOKEN));

    let error = mac
        .relay
        .annotation_deliver(delivery(None, "env-1"), host_prompt(port, Arc::default()))
        .await
        .unwrap_err();
    assert!(error.starts_with("conn.unavailable:"), "{error}");
    assert!(!error.contains(TOKEN));
}

#[tokio::test]
async fn annotation_deliver_mac_clone_not_running_is_unavailable_and_not_started() {
    let (port, posts) = conn_server(StatusCode::OK, json!({"posted":true})).await;
    for state in ["stopped", "paused", "suspended"] {
        let mac = mac(state, port);
        let error = mac
            .relay
            .annotation_deliver(delivery(Some(INSTANCE), "env-1"), no_host)
            .await
            .unwrap_err();
        assert!(error.starts_with("conn.unavailable:"), "{error}");
        // Only the list ran: no start, resume or exec reached the clone.
        let runs = mac.runs.lock().unwrap();
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert!(matches!(runs[0], VmpalCommand::List));
    }
    assert_eq!(posts.load(Ordering::SeqCst), 0);
}
