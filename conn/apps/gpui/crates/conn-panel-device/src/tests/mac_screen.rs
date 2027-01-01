//! A Mac's Remote Control service on loopback, with one real picture. Shared with `conn-app`'s tests.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures::{SinkExt as _, StreamExt as _};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;

/// Accepts viewers of `node` and shows them a picture once told to.
pub(crate) struct MacScreen {
    pub(crate) url: String,
    /// The viewers it accepted.
    pub(crate) viewers: Arc<AtomicUsize>,
    /// The presses of a button they sent.
    pub(crate) presses: Arc<AtomicUsize>,
    picture: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl MacScreen {
    pub(crate) async fn start(node: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a port");
        let url = format!("http://{}", listener.local_addr().expect("an address"));
        let viewers = Arc::<AtomicUsize>::default();
        let (picture, shows) = watch::channel(false);
        let count = Arc::clone(&viewers);
        let presses = Arc::<AtomicUsize>::default();
        let pressed = Arc::clone(&presses);
        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(serve(
                    tcp,
                    node,
                    Arc::clone(&count),
                    Arc::clone(&pressed),
                    shows.clone(),
                ));
            }
        });
        Self {
            url,
            viewers,
            presses,
            picture,
            task,
        }
    }

    /// Sends the picture to every viewer, now and later.
    pub(crate) fn show_picture(&self) {
        self.picture.send_replace(true);
    }
}

impl Drop for MacScreen {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(
    mut tcp: TcpStream,
    node: &str,
    viewers: Arc<AtomicUsize>,
    presses: Arc<AtomicUsize>,
    mut shows: watch::Receiver<bool>,
) {
    let mut head = [0; 4096];
    let Ok(read) = tcp.peek(&mut head).await else {
        return;
    };
    if head[..read].starts_with(b"GET /.well-known/remote-control ") {
        let _ = tcp.read(&mut head).await;
        let body = format!(r#"{{"version":1,"node":"{node}"}}"#);
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = tcp.write_all(answer.as_bytes()).await;
        return;
    }
    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
        return;
    };
    viewers.fetch_add(1, Ordering::SeqCst);
    let (mut out, mut from_viewer) = ws.split();
    for text in [
        r#"{"type":"hello","protocol_version":1,"control_granted":true,"tcc":{"screen_capture":true,"accessibility":true,"post_events":true},"secure_input":false,"screen_locked":false}"#,
        r#"{"type":"config","epoch":1,"display_id":1,"logical_width":16,"logical_height":16,"encoded_width":16,"encoded_height":16,"scale":1.0}"#,
    ] {
        if out.send(Message::text(text)).await.is_err() {
            return;
        }
    }
    let watch = async {
        if shows.wait_for(|shows| *shows).await.is_ok() {
            for part in [avcc_record(), [&[2], KEYFRAME].concat()] {
                let _ = out.send(Message::binary(part)).await;
            }
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = watch => {}
        () = async {
            while let Some(Ok(said)) = from_viewer.next().await {
                let said = said.to_text().unwrap_or_default();
                if said.contains(r#""type":"pointer""#) && said.contains(r#""kind":"down""#) {
                    presses.fetch_add(1, Ordering::SeqCst);
                }
            }
        } => {}
    }
}

/// `conn-video`'s own 16 by 16 blue test stream.
const SPS: &[u8] = &[
    0x67, 0x42, 0xc0, 0x0a, 0xd9, 0x1e, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
    0x00, 0xc8, 0x3c, 0x48, 0x99, 0x20,
];
const PPS: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];
const KEYFRAME: &[u8] = &[
    0, 0, 0, 19, 0x65, 0x88, 0x84, 0x0a, 0xf1, 0x18, 0xa0, 0x00, 0x27, 0xa7, 0x1c, 0x00, 0x04,
    0xbe, 0x23, 0x80, 0x00, 0x82, 0xee,
];

/// The tagged `avcC` record of [`SPS`] and [`PPS`].
fn avcc_record() -> Vec<u8> {
    let length = |unit: &[u8]| u16::try_from(unit.len()).expect("short").to_be_bytes();
    [
        &[1, 1, SPS[1], SPS[2], SPS[3], 0xff, 0xe1],
        &length(SPS)[..],
        SPS,
        &[1],
        &length(PPS)[..],
        PPS,
    ]
    .concat()
}
