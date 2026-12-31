//! A voice call's signaling for the iPhone app: [`conn_client::voice_calls`] as one object that
//! Swift can read and stop at the same time. The app keeps the WebRTC media.
//! `apps/server/docs/voice-calls.md` is the contract.
//!
//! SDP holds ICE credentials: nothing here logs it, and `Debug` leaves it out.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use conn_client::Connection;
use conn_client::voice_calls::{VoiceCall as Signaling, VoiceCallError};
use conn_contract::{
    OrchestrationVoiceCallEndReason as EndReason, OrchestrationVoiceCallErrorReason as Refusal,
    OrchestrationVoiceCallEvent,
};
use tokio::sync::{Mutex, mpsc};

/// How long a hang-up waits for the server's `ended`, which comes within five seconds, before the
/// stream is dropped. That hangs up as well.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a call ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiVoiceCallEnd {
    /// This client hung up.
    Stopped,
    /// Codex ended it.
    Closed,
    /// Codex reported an error on it.
    Failed,
    /// The thread's Codex session went away.
    Lost,
}

/// What happened on a call: the answer once, then the end once.
#[derive(Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiVoiceCallEvent {
    /// The remote description for the peer connection.
    Answer {
        sdp: String,
    },
    Ended {
        reason: FfiVoiceCallEnd,
    },
}

impl fmt::Debug for FfiVoiceCallEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Answer { .. } => f.write_str("Answer { sdp: <redacted> }"),
            Self::Ended { reason } => f.debug_struct("Ended").field("reason", reason).finish(),
        }
    }
}

/// Why a call did not start or broke off. The messages are safe to show.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiVoiceCallError {
    /// An older server: it has no voice calls.
    #[error("This server does not support voice calls yet.")]
    Unavailable,
    #[error("This device may not start voice calls.")]
    Forbidden,
    /// A turn, an active goal or another call runs on the thread. It is left alone.
    #[error("{reason}")]
    Busy { reason: String },
    #[error("{reason}")]
    Refused { reason: String },
    #[error("The connection to the server was lost.")]
    Disconnected,
    #[error("The voice call failed.")]
    Failed,
}

impl From<VoiceCallError> for FfiVoiceCallError {
    fn from(error: VoiceCallError) -> Self {
        match error {
            VoiceCallError::Unavailable => Self::Unavailable,
            VoiceCallError::Forbidden => Self::Forbidden,
            VoiceCallError::Refused {
                reason: Refusal::Busy,
                message,
                ..
            } => Self::Busy { reason: message },
            VoiceCallError::Refused { message, .. } => Self::Refused { reason: message },
            VoiceCallError::Disconnected => Self::Disconnected,
            VoiceCallError::Failed => Self::Failed,
        }
    }
}

impl From<OrchestrationVoiceCallEvent> for FfiVoiceCallEvent {
    fn from(event: OrchestrationVoiceCallEvent) -> Self {
        match event {
            OrchestrationVoiceCallEvent::Answer(answer) => Self::Answer { sdp: answer.sdp },
            OrchestrationVoiceCallEvent::Ended(ended) => Self::Ended {
                reason: match ended.reason {
                    EndReason::Stopped => FfiVoiceCallEnd::Stopped,
                    EndReason::Closed => FfiVoiceCallEnd::Closed,
                    EndReason::Failed => FfiVoiceCallEnd::Failed,
                    EndReason::Lost => FfiVoiceCallEnd::Lost,
                },
            },
        }
    }
}

type Event = Result<FfiVoiceCallEvent, FfiVoiceCallError>;

/// One call this device owns, on the connection it started on. Releasing it hangs up.
#[derive(Debug, uniffi::Object)]
pub struct VoiceCall {
    events: Mutex<mpsc::Receiver<Event>>,
    stop: mpsc::Sender<()>,
}

impl VoiceCall {
    /// Starts the call at once, so its offer goes to the session that is up now or to none.
    pub(crate) fn start(
        connection: &Connection,
        runtime: &tokio::runtime::Handle,
        thread_id: &str,
        sdp: String,
    ) -> Arc<Self> {
        let call = connection.start_voice_call(thread_id, sdp);
        let (events_tx, events) = mpsc::channel(2);
        let (stop, stop_rx) = mpsc::channel(1);
        runtime.spawn(drive(call, events_tx, stop_rx));
        Arc::new(Self {
            events: Mutex::new(events),
            stop,
        })
    }
}

#[uniffi::export]
impl VoiceCall {
    /// The next thing that happened. `None` after the end or an error.
    ///
    /// # Errors
    ///
    /// Returns [`FfiVoiceCallError`] once, when the call was refused or broke off.
    pub async fn next(&self) -> Result<Option<FfiVoiceCallEvent>, FfiVoiceCallError> {
        self.events.lock().await.recv().await.transpose()
    }

    /// Hangs up, also while the call starts. It returns at once, and a repeat changes nothing.
    pub fn stop(&self) {
        let _ = self.stop.try_send(());
    }
}

/// Owns the signaling: reads it, and sends one hang-up when asked.
async fn drive(mut call: Signaling, events: mpsc::Sender<Event>, mut stop: mpsc::Receiver<()>) {
    let mut stopping = false;
    let given_up = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(given_up);
    loop {
        tokio::select! {
            biased;
            asked = stop.recv(), if !stopping => {
                // Without the app's object the call is over: dropping it hangs up.
                if asked.is_none() {
                    return;
                }
                stopping = true;
                given_up.as_mut().reset(tokio::time::Instant::now() + STOP_TIMEOUT);
                if !matches!(tokio::time::timeout(STOP_TIMEOUT, call.stop()).await, Ok(Ok(()))) {
                    return;
                }
            }
            () = events.closed(), if stopping => return,
            () = &mut given_up, if stopping => return,
            event = call.next() => {
                let Some(event) = event else { return };
                let over = !matches!(event, Ok(OrchestrationVoiceCallEvent::Answer(_)));
                let event = event.map(Into::into).map_err(Into::into);
                if events.send(event).await.is_err() || over {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use conn_client::{ClientEvent, Credential, ProtocolPreference, ServerConfig, StartOptions};
    use conn_ws::{Exit, FromClient, FromServer};
    use futures::{SinkExt as _, StreamExt as _};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;

    const OFFER: &str = "v=0\r\na=ice-pwd:synthetic-offer\r\n";

    /// A Conn Server's voice signaling. The thread's id says what a start on it does. Every
    /// request and interrupt is told to `heard`.
    async fn serve(heard: mpsc::UnboundedSender<(String, Value)>) -> url::Url {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let address = listener.local_addr().expect("address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let heard = heard.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let mut started = None;
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let request = match frame {
                                FromClient::Request(request) => request,
                                FromClient::Interrupt { .. } => {
                                    let _ = heard.send(("interrupt".to_owned(), Value::Null));
                                    continue;
                                }
                                _ => continue,
                            };
                            let _ = heard.send((request.tag.clone(), request.payload.clone()));
                            let chunk = |id: &conn_ws::RequestId, value: Value| FromServer::Chunk {
                                request_id: id.clone(),
                                values: vec![value],
                            };
                            let exit = |id: &conn_ws::RequestId, exit: Exit| FromServer::Exit {
                                request_id: id.clone(),
                                exit,
                            };
                            let call = request.payload["callId"].clone();
                            let thread = request.payload["threadId"].clone();
                            let refused = |reason: &str| {
                                Exit::fail(json!({
                                    "_tag": "OrchestrationVoiceCallError", "threadId": thread,
                                    "reason": reason, "message": format!("refused: {reason}"),
                                    "retryable": true,
                                }))
                            };
                            let replies = match (request.tag.as_str(), thread.as_str()) {
                                ("orchestration.startVoiceCall", Some("busy")) => {
                                    vec![exit(&request.id, refused("busy"))]
                                }
                                ("orchestration.startVoiceCall", Some("no-history")) => {
                                    vec![exit(&request.id, refused("unsupported"))]
                                }
                                ("orchestration.startVoiceCall", Some("old-server")) => {
                                    vec![exit(
                                        &request.id,
                                        Exit::die(json!({"name": "ConnServerNotSupported"})),
                                    )]
                                }
                                ("orchestration.startVoiceCall", Some("drops")) => return,
                                ("orchestration.startVoiceCall", _) => {
                                    started = Some(request.id.clone());
                                    if thread == "silent" {
                                        continue;
                                    }
                                    let answer = json!({
                                        "kind": "answer", "callId": call,
                                        "sdp": "v=0\r\na=ice-pwd:synthetic-answer\r\n",
                                    });
                                    vec![chunk(&request.id, answer)]
                                }
                                ("orchestration.stopVoiceCall", _) => {
                                    let mut replies =
                                        vec![exit(&request.id, Exit::success(Value::Null))];
                                    if let Some(id) = started.take() {
                                        let ended = json!({
                                            "kind": "ended", "callId": call, "reason": "stopped",
                                        });
                                        replies.push(chunk(&id, ended));
                                        replies.push(exit(&id, Exit::success(Value::Null)));
                                    }
                                    replies
                                }
                                _ => continue,
                            };
                            for reply in replies {
                                let text = serde_json::to_string(&reply).expect("encode");
                                if ws.send(Message::Text(text.into())).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        url::Url::parse(&format!("http://{address}")).expect("url")
    }

    async fn client() -> (
        Connection,
        mpsc::Receiver<ClientEvent>,
        mpsc::UnboundedReceiver<(String, Value)>,
    ) {
        let (heard_tx, heard) = mpsc::unbounded_channel();
        let url = serve(heard_tx).await;
        let (connection, mut events) = Connection::start_with_options(
            ServerConfig {
                http_base_url: url,
                credential: Credential::Bearer("synthetic".to_owned()),
            },
            &tokio::runtime::Handle::current(),
            StartOptions {
                protocol: ProtocolPreference::JsonWsV2,
                ..StartOptions::default()
            },
        );
        while let Some(event) = events.recv().await {
            if matches!(
                event,
                ClientEvent::Status(conn_client::ConnectionStatus::Connected)
            ) {
                break;
            }
        }
        (connection, events, heard)
    }

    fn dial(connection: &Connection, thread: &str) -> Arc<VoiceCall> {
        let runtime = tokio::runtime::Handle::current();
        VoiceCall::start(connection, &runtime, thread, OFFER.to_owned())
    }

    async fn next(call: &VoiceCall) -> Result<Option<FfiVoiceCallEvent>, FfiVoiceCallError> {
        tokio::time::timeout(Duration::from_secs(5), call.next())
            .await
            .expect("the call says something")
    }

    async fn hear(heard: &mut mpsc::UnboundedReceiver<(String, Value)>, tag: &str) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some((heard, payload)) = heard.recv().await {
                if heard == tag {
                    return payload;
                }
            }
            Value::Null
        })
        .await
        .expect("the server hears it")
    }

    #[tokio::test]
    async fn voice_call_answers_and_stops_once_while_it_is_read() {
        let (connection, _events, mut heard) = client().await;
        let call = dial(&connection, "t1");
        let sent = hear(&mut heard, "orchestration.startVoiceCall").await;
        assert_eq!(
            (&sent["threadId"], &sent["sdp"]),
            (&json!("t1"), &json!(OFFER))
        );
        let answer = next(&call).await.expect("answered").expect("answer");
        assert!(!format!("{answer:?} {call:?}").contains("synthetic"));
        assert_eq!(
            answer,
            FfiVoiceCallEvent::Answer {
                sdp: "v=0\r\na=ice-pwd:synthetic-answer\r\n".to_owned()
            }
        );

        // The reader waits while the app hangs up, twice.
        let (ended, ()) = tokio::join!(next(&call), async {
            tokio::task::yield_now().await;
            call.stop();
            call.stop();
        });
        let stopped = FfiVoiceCallEvent::Ended {
            reason: FfiVoiceCallEnd::Stopped,
        };
        assert_eq!(ended, Ok(Some(stopped)));
        assert_eq!(next(&call).await, Ok(None));
        call.stop();
        assert_eq!(
            hear(&mut heard, "orchestration.stopVoiceCall").await["callId"],
            sent["callId"]
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(heard.try_recv().is_err(), "one stop, and nothing after it");
    }

    #[tokio::test]
    async fn voice_call_hangs_up_before_the_answer_and_when_it_is_released() {
        let (connection, _events, mut heard) = client().await;
        // Stopped and released at once, as the app does on its way out: the stop still goes.
        let call = dial(&connection, "silent");
        hear(&mut heard, "orchestration.startVoiceCall").await;
        call.stop();
        drop(call);
        hear(&mut heard, "orchestration.stopVoiceCall").await;

        let released = dial(&connection, "silent");
        hear(&mut heard, "orchestration.startVoiceCall").await;
        drop(released);
        hear(&mut heard, "interrupt").await;
    }

    #[tokio::test]
    async fn voice_call_refusals_are_typed_and_final() {
        let (connection, _events, _heard) = client().await;
        let busy = FfiVoiceCallError::Busy {
            reason: "refused: busy".to_owned(),
        };
        let refused = FfiVoiceCallError::Refused {
            reason: "refused: unsupported".to_owned(),
        };
        for (thread, expected) in [
            ("busy", busy),
            ("no-history", refused),
            ("old-server", FfiVoiceCallError::Unavailable),
            ("drops", FfiVoiceCallError::Disconnected),
        ] {
            let call = dial(&connection, thread);
            assert_eq!(next(&call).await, Err(expected), "{thread}");
            assert_eq!(next(&call).await, Ok(None), "{thread}: nothing follows");
        }
    }
}
