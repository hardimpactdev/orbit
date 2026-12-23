use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::ScreenTarget;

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
fn hub_host_appears_beside_vm_and_closes_when_removed(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    apply(cx, &panel, state("ready", 1));
    let vm = vm_candidate(&rt);
    let node = ScreenTarget::hub_host(&ready_node(), None, &vm.hub, rt.handle()).unwrap();
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_visible(true, cx);
            p.set_screen_candidates(vec![vm.clone()], cx);
            p.set_screen_candidates(vec![node, vm.into()], cx);
        })
    });
    let rows = labels(cx, window);
    for label in ["Open mini screen", "Open mac-vm-1 screen"] {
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
