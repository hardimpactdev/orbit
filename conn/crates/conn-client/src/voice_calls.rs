//! Signaling of a voice call on an existing Codex thread (`orchestration.startVoiceCall`,
//! `orchestration.stopVoiceCall`). The app keeps the WebRTC media: it sends its SDP offer here
//! and gives the answer to its peer connection. `docs/voice-calls.md` in `apps/server` is the
//! whole contract.
//!
//! A call belongs to the connection it started on. It is never sent again after a reconnect:
//! losing the connection ends it.

use conn_contract::{
    OrchestrationStartVoiceCallError, OrchestrationStartVoiceCallInput,
    OrchestrationStopVoiceCallInput, OrchestrationVoiceCallErrorReason,
    OrchestrationVoiceCallEvent,
};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};

use crate::{ClientError, Connection, StreamId};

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
    connection: Connection,
    input: OrchestrationStopVoiceCallInput,
    stream: StreamId,
    events: mpsc::Receiver<Value>,
    exit: Option<oneshot::Receiver<Result<(), ClientError>>>,
    ended: bool,
}

impl std::fmt::Debug for VoiceCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VoiceCall")
            .field("input", &self.input)
            .field("ended", &self.ended)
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
        let (stream, events, exit) = self.session_stream(TAG_START, payload);
        VoiceCall {
            connection: self.clone(),
            input: OrchestrationStopVoiceCallInput {
                call_id,
                thread_id: thread_id.to_owned(),
            },
            stream,
            events,
            exit: Some(exit),
            ended: false,
        }
    }
}

impl VoiceCall {
    /// The next thing that happened: the answer once, then the end once, or an error in place
    /// of either. `None` after the end or an error.
    pub async fn next(&mut self) -> Option<Result<OrchestrationVoiceCallEvent, VoiceCallError>> {
        if self.ended {
            return None;
        }
        if let Some(event) = self.events.recv().await {
            let event = serde_json::from_value(event).map_err(|_| VoiceCallError::Failed);
            match event {
                Ok(OrchestrationVoiceCallEvent::Answer(_)) => {}
                Ok(OrchestrationVoiceCallEvent::Ended(_)) => self.ended = true,
                Err(_) => self.finish(),
            }
            return Some(event);
        }
        // The stream closed without an end: a refusal, or a lost connection.
        let exit = match self.exit.take() {
            Some(exit) => exit.await,
            None => return None,
        };
        self.ended = true;
        Some(Err(match exit {
            Ok(Err(error)) => error.into(),
            Ok(Ok(())) => VoiceCallError::Failed,
            Err(_) => VoiceCallError::Disconnected,
        }))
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
        let payload = serde_json::to_value(&self.input).map_err(|_| VoiceCallError::Failed)?;
        let stopped = self
            .connection
            .call_on_stream(self.stream, TAG_STOP, payload)
            .await;
        match stopped.map_err(VoiceCallError::from) {
            Ok(_) | Err(VoiceCallError::Disconnected) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn finish(&mut self) {
        self.ended = true;
        self.connection.cancel_stream(self.stream);
    }
}

impl Drop for VoiceCall {
    fn drop(&mut self) {
        if !self.ended {
            self.finish();
        }
    }
}
