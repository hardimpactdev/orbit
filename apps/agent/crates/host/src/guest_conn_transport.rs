//! Bounded Conn control-plane requests over a verified guest's loopback.

use std::os::fd::{AsFd, OwnedFd};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Method, Url};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};
use tokio_tungstenite::{connect_async_with_config, MaybeTlsStream, WebSocketStream};
use zeroize::Zeroizing;

use crate::Failure;

const WORK_TIME: Duration = Duration::from_secs(42);
const MAX_ANSWER: usize = 1024 * 1024;

pub(super) fn failed() -> Failure {
    Failure::new(
        "conn.guest_request_failed",
        "the guest server gave no verified answer",
    )
}

pub(super) fn local_origin(text: &str) -> Result<Url, Failure> {
    let url = Url::parse(text).map_err(|_| failed())?;
    if url.scheme() != "http"
        || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))
        || url.origin().ascii_serialization() != text
    {
        return Err(failed());
    }
    Ok(url)
}

pub(super) fn in_guest<T: Send>(
    network: OwnedFd,
    execute: impl FnOnce(&tokio::runtime::Runtime) -> Result<T, Failure> + Send,
) -> Result<T, Failure> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, move || {
                // The namespace is confined to this thread, including Tokio's socket reactor.
                rustix::thread::move_into_link_name_space(
                    network.as_fd(),
                    Some(rustix::thread::LinkNameSpaceType::Network),
                )
                .map_err(|_| failed())?;
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| failed())?;
                execute(&runtime)
            })
            .map_err(|_| failed())?
            .join()
            .map_err(|_| failed())?
    })
}

pub(super) struct Transport {
    origin: Url,
    token: Zeroizing<String>,
    http: Client,
    deadline: Instant,
    socket: Option<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    next_id: u32,
}

impl Transport {
    pub(super) fn new(origin: Url, token: Zeroizing<String>) -> Result<Self, Failure> {
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(3))
            .build()
            .map_err(|_| failed())?;
        Ok(Self {
            origin,
            token,
            http,
            deadline: Instant::now() + WORK_TIME,
            socket: None,
            next_id: 0,
        })
    }

    fn left(&self) -> Result<Duration, Failure> {
        self.deadline
            .checked_duration_since(Instant::now())
            .ok_or_else(failed)
    }

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "The flags represent independent properties of the request"
    )]
    pub(super) async fn http(
        &self,
        method: Method,
        path: &str,
        auth: bool,
    ) -> Result<Value, Failure> {
        let url = self.origin.join(path).map_err(|_| failed())?;
        if url.origin() != self.origin.origin() {
            return Err(failed());
        }
        let mut request = self.http.request(method, url).timeout(self.left()?);
        if auth {
            request = request
                .bearer_auth(self.token.as_str())
                .header("x-t3-orchestration-protocol", "2");
        }
        let mut response = request.send().await.map_err(|_| failed())?;
        if !response.status().is_success() {
            return Err(failed());
        }
        let mut bytes = Zeroizing::new(Vec::new());
        while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
            if bytes.len().saturating_add(chunk.len()) > MAX_ANSWER {
                return Err(failed());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| failed())
    }

    async fn connect(&mut self) -> Result<(), Failure> {
        let mut reply = self
            .http(Method::POST, "/api/auth/websocket-ticket", true)
            .await?;
        let ticket = reply.get_mut("ticket").ok_or_else(failed)?.take();
        let Value::String(ticket) = ticket else {
            return Err(failed());
        };
        let ticket = Zeroizing::new(ticket);
        if ticket.is_empty() || ticket.len() > 4096 || ticket.chars().any(char::is_control) {
            return Err(failed());
        }
        let mut url = self.origin.join("/ws").map_err(|_| failed())?;
        url.set_scheme("ws").map_err(|()| failed())?;
        url.query_pairs_mut()
            .append_pair("orchestrationProtocol", "2")
            .append_pair("wsTicket", &ticket);
        let config = WebSocketConfig::default()
            .max_frame_size(Some(MAX_ANSWER))
            .max_message_size(Some(MAX_ANSWER));
        let (socket, _) = tokio::time::timeout(
            self.left()?,
            connect_async_with_config(url.as_str(), Some(config), true),
        )
        .await
        .map_err(|_| failed())?
        .map_err(|_| failed())?;
        self.socket = Some(socket);
        Ok(())
    }

    pub(super) async fn rpc(
        &mut self,
        tag: &'static str,
        payload: &Value,
    ) -> Result<Value, Failure> {
        if self.socket.is_none() {
            self.connect().await?;
        }
        self.next_id += 1;
        let id = self.next_id.to_string();
        let left = self.left()?;
        let socket = self.socket.as_mut().ok_or_else(failed)?;
        tokio::time::timeout(left, async {
            let frame =
                json!({"_tag": "Request", "id": id, "tag": tag, "payload": payload, "headers": []});
            socket
                .send(Message::Text(frame.to_string().into()))
                .await
                .map_err(|_| failed())?;
            while let Some(message) = socket.next().await {
                let message = message.map_err(|_| failed())?;
                match message {
                    Message::Text(text) => {
                        for line in text.lines().filter(|line| !line.is_empty()) {
                            match response(line, &id)? {
                                Reply::Ignore => {}
                                Reply::Pong => socket
                                    .send(Message::Text(r#"{"_tag":"Pong"}"#.into()))
                                    .await
                                    .map_err(|_| failed())?,
                                Reply::Value(value, streaming) => {
                                    if streaming {
                                        let interrupt =
                                            json!({"_tag": "Interrupt", "requestId": id});
                                        socket
                                            .send(Message::Text(interrupt.to_string().into()))
                                            .await
                                            .map_err(|_| failed())?;
                                    }
                                    return Ok(value);
                                }
                            }
                        }
                    }
                    Message::Close(_) => return Err(failed()),
                    _ => {}
                }
            }
            Err(failed())
        })
        .await
        .map_err(|_| failed())?
    }
}

#[derive(Deserialize)]
struct Frame {
    #[serde(rename = "_tag")]
    tag: String,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    exit: Option<Exit>,
    values: Option<Vec<Value>>,
}

#[derive(Deserialize)]
#[serde(tag = "_tag")]
enum Exit {
    Success {
        value: Value,
    },
    #[serde(other)]
    Failure,
}

enum Reply {
    Ignore,
    Pong,
    Value(Value, bool),
}

fn response(line: &str, id: &str) -> Result<Reply, Failure> {
    let frame: Frame = serde_json::from_str(line).map_err(|_| failed())?;
    if frame.tag == "Ping" {
        return Ok(Reply::Pong);
    }
    if frame.request_id.as_deref() != Some(id) {
        return Ok(Reply::Ignore);
    }
    match (frame.tag.as_str(), frame.exit, frame.values) {
        ("Exit", Some(Exit::Success { value }), _) => Ok(Reply::Value(value, false)),
        ("Chunk", _, Some(values)) => values
            .into_iter()
            .next()
            .map(|value| Reply::Value(value, true))
            .ok_or_else(failed),
        ("Exit" | "Chunk", _, _) => Err(failed()),
        _ => Ok(Reply::Ignore),
    }
}

#[cfg(test)]
mod tests {
    use super::{local_origin, response, Reply};
    use serde_json::json;

    #[test]
    fn only_a_literal_guest_loopback_origin_is_allowed() {
        for origin in ["http://127.0.0.1:3773", "http://[::1]:3773"] {
            assert!(local_origin(origin).is_ok());
        }
        for origin in [
            "http://localhost:3773",
            "https://127.0.0.1",
            "http://127.0.0.2",
            "http://127.0.0.1/request",
            "http://user@127.0.0.1",
            "http://127.0.0.1?x=y",
            "http://127.1:3773",
        ] {
            assert!(local_origin(origin).is_err());
        }
    }

    #[test]
    fn only_a_matching_success_or_stream_chunk_answers_a_call() {
        assert!(matches!(
            response(r#"{"_tag":"Ping"}"#, "1"),
            Ok(Reply::Pong)
        ));
        assert!(matches!(
            response(
                r#"{"_tag":"Exit","requestId":"2","exit":{"_tag":"Failure"}}"#,
                "1"
            ),
            Ok(Reply::Ignore)
        ));
        assert!(
            matches!(response(r#"{"_tag":"Chunk","requestId":"1","values":[7,8]}"#, "1"), Ok(Reply::Value(value, true)) if value == json!(7))
        );
        assert!(
            matches!(response(r#"{"_tag":"Exit","requestId":"1","exit":{"_tag":"Success","value":7}}"#, "1"), Ok(Reply::Value(value, false)) if value == json!(7))
        );
        assert!(response(
            r#"{"_tag":"Exit","requestId":"1","exit":{"_tag":"Failure","cause":"private reply"}}"#,
            "1"
        )
        .is_err());
    }
}
