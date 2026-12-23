use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use conn_client::{Connection, Credential, ServerConfig};
use futures::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::*;
use crate::{HostScreenCandidate, ScreenTarget};

const READY: &str = r#"{"available":true,"enabled":true}"#;
const OFF: &str = r#"{"available":true,"enabled":false}"#;

struct Host {
    candidate: ScreenTarget,
    probes: Arc<AtomicUsize>,
    closed: std::sync::mpsc::Receiver<bool>,
}

impl Host {
    fn new(
        rt: &tokio::runtime::Runtime,
        name: &str,
        id: &'static str,
        status: &'static str,
        body: &'static str,
    ) -> Self {
        let listener = rt.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let http_base_url =
            url::Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let probes = Arc::new(AtomicUsize::new(0));
        let count = probes.clone();
        let (close_tx, closed) = std::sync::mpsc::channel();
        rt.spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut buf = [0; 4096];
                let Ok(n) = tcp.peek(&mut buf).await else { continue };
                let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                if head.starts_with("get /api/screen/ws ") {
                    assert!(head.contains("authorization: bearer test-host"));
                    let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                    socket.send(Message::Text(
                        r#"{"type":"config","epoch":7,"display_id":1,"logical_width":1440,"logical_height":900,"encoded_width":1440,"encoded_height":900,"scale":1.0}"#.into(),
                    )).await.unwrap();
                    let mut released = false;
                    while let Some(Ok(message)) = socket.next().await {
                        match message {
                            Message::Text(text) => released |= text.contains("release_all"),
                            Message::Close(_) => break,
                            _ => {}
                        }
                    }
                    let _ = close_tx.send(released);
                    continue;
                }
                let _ = tcp.read(&mut buf).await;
                let descriptor = format!(r#"{{"environmentId":"{id}"}}"#);
                let (code, response) = if head.starts_with("get /.well-known/t3/environment ") {
                    ("200 OK", descriptor.as_str())
                } else if head.starts_with("get /api/screen/status ") {
                    assert!(head.contains("authorization: bearer test-host"));
                    count.fetch_add(1, Ordering::SeqCst);
                    (status, body)
                } else {
                    ("404 Not Found", "{}")
                };
                let _ = tcp.write_all(format!(
                    "HTTP/1.1 {code}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                ).as_bytes()).await;
            }
        });
        let (connection, _events) = Connection::start(
            ServerConfig {
                http_base_url,
                credential: Credential::Bearer("test-host".into()),
            },
            rt.handle(),
        );
        Self {
            candidate: ScreenTarget::Host(HostScreenCandidate {
                label: name.into(),
                current: false,
                environment_id: id.into(),
                server_environment_id: Some(id.into()),
                connection,
            }),
            probes,
            closed,
        }
    }
}

fn wait_until(cx: &mut TestAppContext, mut ready: impl FnMut(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if ready(cx) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the host screen"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui_kit::test]
fn lists_only_usable_hosts_beside_hub_vms_and_closes_a_replaced_connection(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    let vm = ScreenTarget::Instance(vm_candidate(&rt));
    let mini = Host::new(&rt, "mini", "1", "200 OK", READY);
    let nick = Host::new(&rt, "nick", "2", "200 OK", OFF);
    let missing = Host::new(&rt, "missing", "3", "404 Not Found", "{}");
    assert_ne!(mini.candidate.key(), vm.key());
    let list = vec![
        vm.clone(),
        mini.candidate.clone(),
        nick.candidate.clone(),
        missing.candidate.clone(),
    ];
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(list.clone(), cx);
            p.set_visible(true, cx);
        })
    });
    wait_until(cx, |cx| {
        labels(cx, window)
            .iter()
            .any(|label| label == "Open mini screen via Conn Server")
    });
    let rows = labels(cx, window);
    assert!(rows.iter().any(|label| label == "Open mac-vm-1 screen"));
    assert!(
        !rows
            .iter()
            .any(|label| label == "Open nick screen via Conn Server"
                || label == "Open missing screen via Conn Server")
    );
    for host in [&mini, &nick, &missing] {
        assert_eq!(host.probes.load(Ordering::SeqCst), 1);
    }
    cx.update(|cx| panel.update(cx, |p, cx| p.set_screen_candidates(list, cx)));
    cx.update_window(window, |_, w, cx| w.click("vm-row-host-1", cx))
        .unwrap();
    wait_until(cx, |cx| {
        cx.read(|cx| panel.read(cx).vm.config.is_some_and(|c| c.epoch == 7))
    });
    assert_eq!(
        mini.probes.load(Ordering::SeqCst),
        1,
        "same snapshot does not poll"
    );
    let replacement = Host::new(&rt, "mini", "1", "200 OK", OFF);
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(vec![vm, replacement.candidate.clone()], cx);
            assert!(p.vm.stream.is_none() && p.vm.selected.is_none());
        })
    });
    assert!(
        mini.closed
            .recv_timeout(Duration::from_secs(3))
            .expect("host socket closed"),
        "sent release_all"
    );
    assert!(
        !labels(cx, window)
            .iter()
            .any(|label| label == "Open mini screen via Conn Server")
    );
    wait_until(cx, |_| replacement.probes.load(Ordering::SeqCst) == 1);
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(Vec::<ScreenTarget>::new(), cx)
        })
    });
    rt.shutdown_background();
}

#[gpui_kit::test]
fn late_host_probe_cannot_publish_after_connection_replacement_or_drop(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    let host = Host::new(&rt, "mini", "1", "200 OK", READY);
    let replacement = Host::new(&rt, "mini", "1", "200 OK", OFF);
    // Deliver replies in a fixed order, with the same Orbit and server ids. Only
    // the connection changes between the two snapshots.
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_screen_candidates(vec![host.candidate], cx);
            let first = p.vm.probe_gen;
            p.set_screen_candidates(vec![replacement.candidate], cx);
            let second = p.vm.probe_gen;
            assert!(p.vm.apply_probe(second, &[]));
            assert!(!p.vm.apply_probe(first, &["1".into()]));
            p.set_screen_candidates(vec![vm_candidate(&rt)], cx);
            assert!(!p.vm.apply_probe(second, &["1".into()]));
        })
    });
    let rows = labels(cx, window);
    assert!(
        !rows
            .iter()
            .any(|label| label == "Open mini screen via Conn Server")
    );
    assert!(rows.iter().any(|label| label == "Open mac-vm-1 screen"));
}

fn ready_node() -> conn_orbit::fleet::OrbitFleetNode {
    serde_json::from_value(json!({
        "name":"mini", "host":"different-address", "platform":"macos", "online":true,
        "settings":{"remote_control":true}, "remote_control":"ready"
    }))
    .unwrap()
}

#[test]
fn hub_host_requires_an_online_opted_in_ready_mac() {
    let rt = idle_runtime();
    let hub = vm_candidate(&rt).hub;
    let candidate = |node: &_| ScreenTarget::hub_host(node, None, &hub, rt.handle());
    let mut node = ready_node();
    let row = candidate(&node).unwrap();
    assert_eq!(row.key(), "node:mini");
    assert_eq!(row.label(), "mini");
    node.online = false;
    assert!(candidate(&node).is_none());
    node.online = true;
    node.remote_control_enabled = false;
    assert!(candidate(&node).is_none());
    node.remote_control_enabled = true;
    node.platform = Some("linux".into());
    assert!(candidate(&node).is_none());
    node.platform = Some("macos".into());
    for report in [Some("needs_permissions"), Some("not_running"), None] {
        node.remote_control = report.map(str::to_owned);
        assert!(candidate(&node).is_none(), "{report:?}");
    }
}

#[gpui_kit::test]
fn hub_host_survives_interim_probe_and_has_a_distinct_row(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    let vm = vm_candidate(&rt);
    let node = ScreenTarget::hub_host(&ready_node(), None, &vm.hub, rt.handle()).unwrap();
    let interim = Host::new(&rt, "mini", "1", "200 OK", READY);
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_visible(true, cx);
            p.set_screen_candidates(vec![vm.clone().into(), interim.candidate.clone()], cx);
            let generation = p.vm.probe_gen;
            // A Hub refresh can add a host while the same probe is in flight.
            p.set_screen_candidates(vec![node, vm.into(), interim.candidate], cx);
            assert!(p.vm.apply_probe(generation, &["1".into()]));
        })
    });
    let rows = labels(cx, window);
    for label in [
        "Open mini screen",
        "Open mini screen via Conn Server",
        "Open mac-vm-1 screen",
    ] {
        assert!(rows.iter().any(|row| row == label), "missing {label}");
    }
    cx.update_window(window, |_, w, cx| w.click("vm-row-node:mini", cx))
        .unwrap();
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            assert_eq!(p.vm.selected.as_ref().unwrap().key(), "node:mini");
            p.set_screen_candidates(vec![vm_candidate(&rt)], cx);
            assert!(p.vm.selected.is_none() && p.vm.stream.is_none());
        })
    });
}

#[tokio::test]
#[expect(
    clippy::result_large_err,
    reason = "tungstenite fixes the handshake callback error"
)]
async fn hub_host_reconnects_with_a_fresh_node_token_and_stops_on_denial() {
    use conn_orbit::{
        GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitFleetClient,
        gateway::BoxFuture,
    };
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    struct Hub {
        url: String,
        requests: AtomicUsize,
    }

    impl GatewayTransport for Hub {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            assert_eq!(
                request,
                GatewayRequest::post("/nodes/mini/remote-control/token").at_root()
            );
            let number = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
            let response = match number {
                1 | 2 => GatewayResponse {
                    status: 200,
                    body: json!({"data":{"url":self.url, "token":format!("synthetic-{number}"),
                        "expires_at":2_000_000_000}})
                    .to_string(),
                },
                3 => GatewayResponse {
                    status: 403,
                    body: String::new(),
                },
                _ => panic!("denial must stop retries"),
            };
            Box::pin(async move { Ok(response) })
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hub = Arc::new(Hub {
        url: format!("http://{}", listener.local_addr().unwrap()),
        requests: AtomicUsize::new(0),
    });
    let target = ScreenTarget::hub_host(
        &ready_node(),
        None,
        &OrbitFleetClient::new(hub.clone()),
        &tokio::runtime::Handle::current(),
    )
    .unwrap();
    let (_handle, mut receivers) = crate::vm_stream::start_vm_stream(&target);
    tokio::time::timeout(Duration::from_secs(5), async {
        for number in 1..=2 {
            let (mut tcp, _) = listener.accept().await.unwrap();
            assert_eq!(hub.requests.load(Ordering::SeqCst), number);
            let mut buf = [0; 4096];
            let n = tcp.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            assert!(head.starts_with("get /.well-known/remote-control "));
            assert!(!head.contains("authorization:"));
            let body = r#"{"version":1,"node":"mini"}"#;
            tcp.write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            drop(tcp);
            let (tcp, _) = listener.accept().await.unwrap();
            let ws = tokio_tungstenite::accept_hdr_async(tcp, |req: &Request, res: Response| {
                assert_eq!(req.uri().path(), "/screen/ws");
                assert!(req.headers()["authorization"] == format!("Bearer synthetic-{number}"));
                Ok(res)
            })
            .await
            .unwrap();
            drop(ws);
        }
        let mut last = None;
        while let Some(event) = receivers.events_rx.recv().await {
            last = Some(event);
        }
        assert_eq!(
            last,
            Some(VmEvent::Status(VmStatus::Disconnected(
                "access removed".into()
            )))
        );
        assert_eq!(hub.requests.load(Ordering::SeqCst), 3);
    })
    .await
    .expect("two connections and a denied reconnect");
}
