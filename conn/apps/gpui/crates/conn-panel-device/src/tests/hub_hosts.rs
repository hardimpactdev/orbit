use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use conn_orbit::hub::BoxFuture;
use conn_orbit::{HubError, HubRequest, HubResponse, HubTransport, OrbitFleetClient};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::vm_stream::ScreenTarget;

/// The Hub of a panel that shows a Mac's Screen, which never answers.
///
/// Such a panel reads the registry and connects the Screen on [`conn_ui::RT`], whose threads wake it whenever they get
/// that far. The test scheduler fails a test woken from another thread unless parking is allowed. Without an answer
/// those wakes change nothing the test asserts.
fn silent_hub(cx: &TestAppContext) -> OrbitFleetClient {
    struct Silent;

    impl HubTransport for Silent {
        fn send(&self, _: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            Box::pin(std::future::pending())
        }
    }

    cx.executor().allow_parking();
    OrbitFleetClient::new(Arc::new(Silent))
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
fn hub_host_appears_beside_vm_and_closes_when_removed(cx: &mut TestAppContext) {
    let rt = idle_runtime();
    let (window, panel) = mount(cx);
    let vm = vm_candidate(&rt);
    let hub = silent_hub(cx);
    let fleet = |nodes: Vec<conn_orbit::fleet::OrbitFleetNode>| crate::DeviceFleet {
        read: next_read(),
        nodes: Some(nodes),
        vms: vec![vm.clone()],
        hub: Some(hub.clone()),
        ..crate::DeviceFleet::default()
    };
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            p.set_fleet(fleet(vec![ready_node()]), cx);
            p.set_visible(true, cx);
        })
    });
    let rows = labels(cx, window);
    for label in ["Open mini screen", "Open mac-vm-1 screen"] {
        assert_eq!(
            rows.iter().filter(|row| *row == label).count(),
            1,
            "{label}"
        );
    }
    cx.update_window(window, |_, w, cx| w.click("vm-row-node:mini", cx))
        .unwrap();
    cx.update(|cx| {
        panel.update(cx, |p, cx| {
            assert_eq!(p.vm.selected_key().unwrap(), "node:mini");
            p.set_fleet(fleet(Vec::new()), cx);
            assert!(p.vm.selected_key().is_none() && !p.has_active_stream());
        })
    });
    assert!(
        labels(cx, window)
            .iter()
            .any(|row| row == "Open mac-vm-1 screen")
    );
}

/// The Mac sleeps with its Screen open: the thread keeps it, disconnected, and it connects anew once the Mac is ready.
/// Turning Screen off or losing the Mac ends it, and what the user or another viewer ended stays ended.
#[gpui_kit::test]
fn hub_host_screen_survives_sleep_but_not_disable_or_disconnect(cx: &mut TestAppContext) {
    let (window, panel) = mount(cx);
    let hub = silent_hub(cx);
    let hand = |cx: &mut TestAppContext,
                change: &dyn Fn(&mut conn_orbit::fleet::OrbitFleetNode)| {
        let mut node = ready_node();
        change(&mut node);
        let fleet = crate::DeviceFleet {
            read: next_read(),
            nodes: Some(vec![node]),
            hub: Some(hub.clone()),
            ..crate::DeviceFleet::default()
        };
        cx.update(|cx| panel.update(cx, |p, cx| p.set_fleet(fleet, cx)));
    };
    let ready = |cx: &mut TestAppContext| hand(cx, &|_| {});
    let offline = |cx: &mut TestAppContext| hand(cx, &|node| node.online = false);
    let restarting = |cx: &mut TestAppContext| {
        hand(cx, &|node| node.remote_control = Some("not_running".into()))
    };
    let open = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.click("vm-row-node:mini", cx);
        })
        .unwrap();
    };
    let stream = |cx: &TestAppContext| {
        cx.read(|cx| {
            let session = panel.read(cx).vm.selected_session()?;
            Some(session.stream.as_ref().map(|_| session.stream_gen))
        })
    };

    ready(cx);
    cx.update(|cx| panel.update(cx, |p, cx| p.set_visible(true, cx)));
    open(cx);
    let first = stream(cx).flatten().expect("connects");
    for away in [&offline as &dyn Fn(&mut TestAppContext), &restarting] {
        away(cx);
        assert_eq!(stream(cx), Some(None), "still open, and nothing connects");
        ready(cx);
        assert!(stream(cx).flatten().expect("connects again") > first);
    }
    // The Hub refused a grant while the Mac was going: that was its absence, not a decision.
    let end = |cx: &mut TestAppContext, why: &str| {
        cx.update(|cx| {
            panel.update(cx, |p, _| {
                let key = p.vm.selected_key().unwrap().clone();
                p.vm.sessions.get_mut(&key).unwrap().end(why.to_owned());
            });
        });
    };
    end(cx, "not available");
    offline(cx);
    ready(cx);
    assert!(stream(cx).flatten().is_some());
    end(cx, "access removed");
    offline(cx);
    ready(cx);
    assert_eq!(
        stream(cx),
        Some(None),
        "a lost grant does not come back by itself"
    );

    cx.update(|cx| panel.update(cx, |p, cx| p.vm_close(cx)));
    offline(cx);
    ready(cx);
    assert_eq!(stream(cx), None, "disconnected by the user");
    open(cx);
    hand(cx, &|node| node.remote_control_enabled = false);
    assert_eq!(stream(cx), None, "Screen is off");
    ready(cx);
    assert_eq!(stream(cx), None);
}

#[tokio::test]
#[expect(
    clippy::result_large_err,
    reason = "tungstenite fixes the handshake callback error"
)]
async fn hub_host_reconnects_with_a_fresh_node_token_and_stops_on_denial() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    struct Hub {
        url: String,
        requests: AtomicUsize,
    }

    impl HubTransport for Hub {
        fn send(&self, request: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            assert_eq!(
                request,
                HubRequest::post("/nodes/mini/remote-control/token").at_root()
            );
            let number = self.requests.fetch_add(1, Ordering::SeqCst) + 1;
            let response = match number {
                1 | 2 => HubResponse {
                    status: 200,
                    body: json!({"data":{"url":self.url, "token":format!("synthetic-{number}"),
                        "expires_at":2_000_000_000}})
                    .to_string(),
                },
                3 => HubResponse {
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
    let (handle, mut receivers) = crate::vm_stream::start_vm_stream(&target);
    // Only a hang takes this long: the test waits out no backoff.
    tokio::time::timeout(Duration::from_secs(20), async {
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
            // Skips the back-off of 1 s and then 2 s, so the limit covers only the exchanges.
            handle.reconnect_now();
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

/// A screen that is lost after the Hub refused this device waits for the user: no wait ends in another grant.
#[tokio::test]
async fn a_refused_screen_asks_for_no_grant_by_itself() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use conn_orbit::hub::BoxFuture;
    use conn_orbit::{HubError, HubRequest, HubResponse, HubTransport, OrbitFleetClient};

    /// Grants a screen where nobody answers.
    struct Hub(AtomicUsize, String);

    impl HubTransport for Hub {
        fn send(&self, _: HubRequest) -> BoxFuture<'_, Result<HubResponse, HubError>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            let body =
                json!({"data": {"url": self.1, "token": "synthetic", "expires_at": 2_000_000_000}});
            let body = body.to_string();
            Box::pin(async move { Ok(HubResponse { status: 200, body }) })
        }
    }

    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    for refused in [false, true] {
        let hub = Arc::new(Hub(AtomicUsize::new(0), url.clone()));
        let client = OrbitFleetClient::new(hub.clone());
        let runtime = tokio::runtime::Handle::current();
        let target = ScreenTarget::hub_host(&ready_node(), None, &client, &runtime).unwrap();
        let (handle, mut receivers) = crate::vm_stream::start_vm_stream(&target);
        handle.set_refused(refused);
        let last = tokio::time::timeout(Duration::from_secs(4), async {
            let mut last = None;
            while let Some(event) = receivers.events_rx.recv().await {
                last = Some(event);
            }
            last
        })
        .await;
        let asked = hub.0.load(Ordering::SeqCst);
        if refused {
            let ended = matches!(last, Ok(Some(VmEvent::Status(VmStatus::Disconnected(_)))));
            assert!(ended && asked == 1, "{last:?} after {asked}");
        } else {
            assert!(last.is_err() && asked >= 2, "tried again: {asked}");
        }
    }
}
