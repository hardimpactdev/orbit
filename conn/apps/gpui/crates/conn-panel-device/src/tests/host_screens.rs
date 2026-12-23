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
            .any(|label| label == "Open mini screen")
    });
    let rows = labels(cx, window);
    assert!(rows.iter().any(|label| label == "Open mac-vm-1 screen"));
    assert!(
        !rows
            .iter()
            .any(|label| label == "Open nick screen" || label == "Open missing screen")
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
            .any(|label| label == "Open mini screen")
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
    assert!(!rows.iter().any(|label| label == "Open mini screen"));
    assert!(rows.iter().any(|label| label == "Open mac-vm-1 screen"));
}
