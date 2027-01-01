//! What a server hears of a Mac's panel windows, on the wire: the flag beside the older ones, after a
//! reconnect too, and the actions and answers that only a Mac that sent it gets.
#![allow(clippy::expect_used, reason = "a broken fixture should fail the test")]

use std::time::Duration;

use conn_client::{ClientEvent, Connection, Credential, ServerConfig};
use conn_contract::source::{PanelGroupAction, PanelGroupAnswer, PanelResponseFrame};
use conn_ws::{Exit, FromClient, FromServer, Request, encode_server_frame};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

const REQUESTS: &str = "panels.requests";
const RESPOND: &str = "panels.respond";

async fn send(ws: &mut WebSocketStream<TcpStream>, frame: &FromServer) {
    let frame = encode_server_frame(frame);
    ws.send(Message::Text(frame.into())).await.expect("sent");
}

/// Every `panels.*` request of each session, in order. Session 1 ends when `drop_first` says so.
/// Each subscription is sent one request without an action, as an old server's, and one with.
async fn server(
    listener: TcpListener,
    seen: mpsc::UnboundedSender<(u8, Request)>,
    mut drop_first: mpsc::Receiver<()>,
) {
    let mut session = 0;
    while let Ok((tcp, _)) = listener.accept().await {
        let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
            continue;
        };
        session += 1;
        loop {
            let message = tokio::select! {
                message = ws.next() => message,
                Some(()) = drop_first.recv(), if session == 1 => break,
            };
            let Some(Ok(message)) = message else {
                break;
            };
            let Message::Text(text) = message else {
                continue;
            };
            for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                let FromClient::Request(request) = frame else {
                    if matches!(frame, FromClient::Ping) {
                        send(&mut ws, &FromServer::Pong).await;
                    }
                    continue;
                };
                let request_id = request.id.clone();
                if request.tag == REQUESTS {
                    let plain = json!({"requestId": "plain", "threadId": "t", "panel": "files",
                                       "focusWindow": false});
                    let mut grouped = plain.clone();
                    grouped["requestId"] = json!("grouped");
                    grouped["groupAction"] = json!({"kind": "close", "id": "group-1"});
                    let values = vec![plain, grouped];
                    send(&mut ws, &FromServer::Chunk { request_id, values }).await;
                } else if request.tag == RESPOND {
                    let exit = Exit::success(Value::Null);
                    send(&mut ws, &FromServer::Exit { request_id, exit }).await;
                }
                if request.tag.starts_with("panels.") {
                    let _ = seen.send((session, request));
                }
            }
        }
    }
}

async fn next<T>(what: &str, receive: impl Future<Output = Option<T>>) -> T {
    let received = tokio::time::timeout(Duration::from_secs(20), receive).await;
    received
        .unwrap_or_else(|_| panic!("no {what}"))
        .expect(what)
}

/// The next two panel requests: their ids and actions.
async fn asked(
    events: &mut mpsc::Receiver<ClientEvent>,
) -> Vec<(String, Option<PanelGroupAction>)> {
    let mut asked = Vec::new();
    while asked.len() < 2 {
        if let ClientEvent::PanelRequest(frame) = next("event", events.recv()).await {
            asked.push((frame.panel.request_id.clone(), frame.group_action));
        }
    }
    asked
}

#[tokio::test]
async fn the_group_flag_is_in_every_subscription_once_set() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    let (drop_tx, drop_rx) = mpsc::channel(1);
    tokio::spawn(server(listener, seen_tx, drop_rx));
    let config = ServerConfig {
        http_base_url: format!("http://{address}").parse().expect("a url"),
        credential: Credential::Bearer("test-token".to_owned()),
    };
    let (connection, mut events) = Connection::start(config, &tokio::runtime::Handle::current());

    // A client that says nothing of windows, such as the iPhone's, claims none.
    let mac = Some("studio".to_owned());
    connection.subscribe_panel_requests(mac.clone());
    let (session, first) = next("subscription", seen.recv()).await;
    assert_eq!(session, 1);
    assert_eq!(
        first.payload,
        json!({"deviceName": "studio", "hostsAgentTabs": true})
    );
    let close = PanelGroupAction::Close {
        id: "group-1".to_owned(),
    };
    let both = [
        ("plain".to_owned(), None),
        ("grouped".to_owned(), Some(close)),
    ];
    assert_eq!(asked(&mut events).await, both);

    // It renews a live subscription, and says it once.
    connection.set_hosts_panel_groups(true);
    connection.set_hosts_panel_groups(true);
    let flagged = json!({"deviceName": "studio", "hostsAgentTabs": true, "hostsPanelGroups": true});
    let (_, renewed) = next("renewal", seen.recv()).await;
    assert_eq!(renewed.payload, flagged);
    // The older flag and a files thread leave it as it is, and Files alone hosts nothing.
    connection.set_hosts_agent_tabs(false);
    let (_, renewed) = next("renewal", seen.recv()).await;
    let without_tabs = json!({"deviceName": "studio", "hostsPanelGroups": true});
    assert_eq!(renewed.payload, without_tabs);
    connection.set_hosts_agent_tabs(true);
    assert_eq!(next("renewal", seen.recv()).await.1.payload, flagged);
    connection.subscribe_files_thread(mac.clone(), Some("t".to_owned()), true);
    let files = json!({"deviceName": "studio", "filesThread": "t", "filesOnly": true});
    assert_eq!(next("renewal", seen.recv()).await.1.payload, files);
    connection.subscribe_panel_requests(mac);
    assert_eq!(next("renewal", seen.recv()).await.1.payload, flagged);

    // The answer goes out with its own field.
    let answer: PanelResponseFrame = conn_contract::from_json(json!({
        "requestId": "grouped", "ok": true, "groupAnswer": {"kind": "closed", "windowClosed": true},
    }))
    .expect("an answer");
    let closed = PanelGroupAnswer::Closed {
        window_closed: true,
    };
    assert_eq!(answer.group_answer, Some(closed));
    let respond = connection.call::<_, ()>(RESPOND, &answer);
    respond.await.expect("taken");
    let (_, sent) = next("answer", seen.recv()).await;
    assert_eq!(sent.payload["groupAnswer"]["kind"], "closed");

    // The connection drops: the next session starts with the flag.
    drop_tx.send(()).await.expect("dropped");
    let (session, again) = next("subscription", seen.recv()).await;
    assert_eq!((session, again.payload), (2, flagged));
}
