//! Signaling of a voice call on an existing Codex thread (`orchestration.startVoiceCall`,
//! `orchestration.stopVoiceCall`). The app keeps the WebRTC media: it sends its SDP offer here
//! and gives the answer to its peer connection. `docs/voice-calls.md` in `apps/server` is the
//! whole contract.
//!
//! A call belongs to the connection it started on. It is never sent again after a reconnect:
//! losing the connection ends it. Without a connection, also while one is being set up, a call
//! fails at once. An offer whose call was given up is not kept and not sent.

use conn_contract::{
    OrchestrationStartVoiceCallError, OrchestrationStartVoiceCallInput,
    OrchestrationStopVoiceCallInput, OrchestrationVoiceCallErrorReason,
    OrchestrationVoiceCallEvent,
};
use serde_json::Value;
use thiserror::Error;

use crate::{ClientError, Connection, SessionStream};

const TAG_START: &str = "orchestration.startVoiceCall";
const TAG_STOP: &str = "orchestration.stopVoiceCall";
/// `conn-server`'s defect for a method it does not serve, as an older one, or one with voice
/// calls off, answers.
const NOT_SUPPORTED: &str = "ConnServerNotSupported";

/// Why a call did not start, or its stop failed. No variant holds SDP or a server's raw answer.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum VoiceCallError {
    /// This server has no voice calls, now or at all.
    #[error("This server does not support voice calls.")]
    Unavailable,
    /// The session lacks `orchestration:operate`.
    #[error("This device may not start voice calls.")]
    Forbidden,
    /// The server refused the call; `message` is safe to show.
    #[error("{message}")]
    Refused {
        reason: OrchestrationVoiceCallErrorReason,
        message: String,
        /// The same call can start later.
        retryable: bool,
    },
    /// There is no connection, or it went away during the call.
    #[error("The connection to the server was lost.")]
    Disconnected,
    /// The server answered with something this client cannot use.
    #[error("The voice call failed.")]
    Failed,
}

impl From<ClientError> for VoiceCallError {
    fn from(error: ClientError) -> Self {
        let ClientError::Rpc(cause) = error else {
            return match error {
                ClientError::Connection(_) | ClientError::Closed => Self::Disconnected,
                _ => Self::Failed,
            };
        };
        let first = cause.get(0).unwrap_or(&Value::Null);
        if first["defect"]["name"] == NOT_SUPPORTED {
            return Self::Unavailable;
        }
        match serde_json::from_value(first["error"].clone()) {
            Ok(OrchestrationStartVoiceCallError::OrchestrationVoiceCallError(refused)) => {
                Self::Refused {
                    reason: refused.reason,
                    message: refused.message,
                    retryable: refused.retryable,
                }
            }
            Ok(OrchestrationStartVoiceCallError::EnvironmentAuthorizationError(_)) => {
                Self::Forbidden
            }
            Err(_) => Self::Failed,
        }
    }
}

/// A call this client owns. Dropping it hangs up.
pub struct VoiceCall {
    input: OrchestrationStopVoiceCallInput,
    /// `None` once the call ended.
    stream: Option<SessionStream>,
}

impl std::fmt::Debug for VoiceCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceCall")
            .field("input", &self.input)
            .field("ended", &self.stream.is_none())
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Starts a call on `thread_id` with the WebRTC offer `sdp`. Read [`VoiceCall::next`] for
    /// the answer, a refusal and the end.
    #[must_use]
    pub fn start_voice_call(&self, thread_id: &str, sdp: String) -> VoiceCall {
        let call_id = format!(
            "call-{}",
            self.next_stream_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let payload = serde_json::to_value(OrchestrationStartVoiceCallInput {
            call_id: call_id.clone(),
            thread_id: thread_id.to_owned(),
            sdp,
        })
        .unwrap_or(Value::Null);
        VoiceCall {
            input: OrchestrationStopVoiceCallInput {
                call_id,
                thread_id: thread_id.to_owned(),
            },
            stream: Some(self.session_stream(TAG_START, payload)),
        }
    }
}

impl VoiceCall {
    /// The next thing that happened: the answer once, then the end once, or an error in place
    /// of either. `None` after the end or an error.
    pub async fn next(&mut self) -> Option<Result<OrchestrationVoiceCallEvent, VoiceCallError>> {
        let event = match self.stream.as_mut()?.next().await {
            Ok(event) => serde_json::from_value(event).map_err(|_| VoiceCallError::Failed),
            // The stream closed without an end: a refusal, or a lost connection.
            Err(Ok(())) => Err(VoiceCallError::Failed),
            Err(Err(error)) => Err(error.into()),
        };
        match (&event, self.stream.take()) {
            (Ok(OrchestrationVoiceCallEvent::Answer(_)), stream) => self.stream = stream,
            (Ok(OrchestrationVoiceCallEvent::Ended(_)), Some(stream)) => stream.ended(),
            _ => {}
        }
        Some(event)
    }

    /// Asks the server to hang up, also while the call starts. [`Self::next`] then reports the
    /// end as [`conn_contract::OrchestrationVoiceCallEndReason::Stopped`].
    ///
    /// The hang-up goes out on the call's own connection only. Once the call ended, or that
    /// connection is gone, which ends the call as well, this does nothing and returns at once.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceCallError`] when the server refused the stop.
    pub async fn stop(&self) -> Result<(), VoiceCallError> {
        let Some(stream) = &self.stream else {
            return Ok(());
        };
        let payload = serde_json::to_value(&self.input).map_err(|_| VoiceCallError::Failed)?;
        let stopped = stream.call(TAG_STOP, payload).await;
        match stopped.map_err(VoiceCallError::from) {
            Ok(_) | Err(VoiceCallError::Disconnected) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::{mpsc, watch};

    use super::*;
    use crate::driver::{Command, take_payload};

    /// A connection on session `session` whose driver never gets to its queue.
    fn blocked(
        session: u64,
    ) -> (
        Connection,
        mpsc::UnboundedReceiver<Command>,
        watch::Sender<u64>,
    ) {
        let (cmd_tx, commands) = mpsc::unbounded_channel();
        let (session_tx, session) = watch::channel(session);
        let connection = Connection {
            cmd_tx,
            next_stream_id: Arc::default(),
            http_base_url: url::Url::parse("http://127.0.0.1:9").expect("url"),
            bearer: Arc::default(),
            http: reqwest::Client::new(),
            no_redirect_http: Arc::default(),
            rt: tokio::runtime::Handle::current(),
            auth_rejected: Arc::default(),
            trust_rejected: Arc::default(),
            identity_mismatch: Arc::default(),
            expected_environment: Arc::default(),
            active_transport: Arc::default(),
            session,
            panels: Arc::default(),
        };
        (connection, commands, session_tx)
    }

    /// How many starts the queue holds, and how many of them still have their offer.
    fn queued(commands: &mut mpsc::UnboundedReceiver<Command>) -> (usize, usize) {
        let starts: Vec<_> = std::iter::from_fn(|| commands.try_recv().ok())
            .filter_map(|command| match command {
                Command::StartSessionStream { payload, .. } => Some(payload),
                _ => None,
            })
            .collect();
        let offers = starts.iter().filter_map(take_payload).count();
        (starts.len(), offers)
    }

    /// Calls given up before the driver gets to them leave no offer in its queue. Without a
    /// session not even a start is queued.
    #[tokio::test]
    async fn given_up_voice_calls_leave_no_offer_in_a_blocked_queue() {
        let dial =
            |connection: &Connection| connection.start_voice_call("t", "v=0 synthetic".to_owned());
        let (connection, mut commands, session) = blocked(1);
        for _ in 0..20 {
            drop(dial(&connection));
        }
        assert_eq!(queued(&mut commands), (20, 0));
        let kept = dial(&connection);
        assert_eq!(queued(&mut commands), (1, 1), "a live call keeps its offer");
        drop(kept);

        // The session ends while the driver has not got to a call and its hang-up.
        let mut call = dial(&connection);
        let (event, stopped, ()) = tokio::join!(
            async { call.next().await },
            async {
                tokio::task::yield_now().await;
                dial(&connection).stop().await
            },
            async {
                tokio::task::yield_now().await;
                session.send_replace(0);
            }
        );
        assert_eq!(event, Some(Err(VoiceCallError::Disconnected)));
        assert_eq!(stopped, Ok(()));
        drop(call);
        assert_eq!(queued(&mut commands), (2, 0));

        let mut none = dial(&connection);
        assert_eq!(none.next().await, Some(Err(VoiceCallError::Disconnected)));
        assert_eq!(none.stop().await, Ok(()));
        for _ in 0..20 {
            drop(dial(&connection));
        }
        assert!(commands.try_recv().is_err(), "nothing is queued");
    }
}
