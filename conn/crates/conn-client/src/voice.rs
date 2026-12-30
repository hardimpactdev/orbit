//! Realtime voice calls: signaling with the Conn Server that runs the thread's agent. The
//! caller makes the WebRTC offer, applies the answer and keeps the media; see
//! `conn/apps/server/docs/voice-calls.md` for the contract.
//!
//! A call belongs to the connection it started on. It never survives that connection, and a
//! start is never queued or sent again: an SDP offer is good for one attempt.

use conn_contract::{
    OrchestrationStartVoiceCallInput, OrchestrationStopVoiceCallInput,
    OrchestrationStopVoiceCallResult, OrchestrationVoiceCallEndReason, OrchestrationVoiceCallError,
    OrchestrationVoiceCallErrorReason, OrchestrationVoiceCallItem,
};
use serde_json::Value;
use thiserror::Error;
use tokio::sync::mpsc;

use crate::{ClientError, Connection, StreamId};

/// The longest offer the server takes.
pub const MAX_OFFER_BYTES: usize = 64 * 1024;

const TAG_START: &str = "orchestration.startVoiceCall";
const TAG_STOP: &str = "orchestration.stopVoiceCall";

/// Why no call started. The thread is as it was.
#[derive(Debug, Error)]
pub enum VoiceCallError {
    /// The server refused; `error.retryable` says whether the same request can succeed later.
    #[error("{}", .0.message)]
    Refused(OrchestrationVoiceCallError),
    /// This session may read threads but not run them.
    #[error("this device may not start voice calls")]
    Forbidden,
    /// The server is older than voice calls.
    #[error("this Conn Server has no voice calls")]
    UnsupportedServer,
    #[error("the call offer is empty or too large")]
    InvalidOffer,
    #[error(transparent)]
    Client(#[from] ClientError),
}

impl VoiceCallError {
    /// Whether the thread was busy: ask again once it is idle.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Refused(error) if error.reason == OrchestrationVoiceCallErrorReason::Busy)
    }
}

/// The server's SDP answer. It never prints.
#[derive(Clone, PartialEq, Eq)]
pub struct AnswerSdp(String);

impl AnswerSdp {
    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for AnswerSdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnswerSdp(<redacted>)")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceCallEnd {
    Server(OrchestrationVoiceCallEndReason),
    /// The connection went away, and the server ended the call with it.
    ConnectionLost,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceCallUpdate {
    Answer(AnswerSdp),
    /// The last update.
    Ended(VoiceCallEnd),
}

/// A call the server accepted. Dropping it hangs up.
#[derive(Debug)]
pub struct VoiceCall {
    connection: Connection,
    stream_id: StreamId,
    thread_id: String,
    call_id: String,
    items: mpsc::Receiver<Result<Value, ClientError>>,
    ended: bool,
}

impl VoiceCall {
    #[must_use]
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// The next update, `None` after [`VoiceCallUpdate::Ended`].
    pub async fn next(&mut self) -> Option<VoiceCallUpdate> {
        if self.ended {
            return None;
        }
        loop {
            let end = match self.items.recv().await {
                Some(Ok(item)) => match serde_json::from_value(item) {
                    Ok(OrchestrationVoiceCallItem::Answer(answer))
                        if answer.call_id == self.call_id =>
                    {
                        return Some(VoiceCallUpdate::Answer(AnswerSdp(answer.answer_sdp)));
                    }
                    Ok(OrchestrationVoiceCallItem::Ended(end)) if end.call_id == self.call_id => {
                        VoiceCallEnd::Server(end.reason)
                    }
                    _ => continue,
                },
                Some(Err(_)) => VoiceCallEnd::Server(OrchestrationVoiceCallEndReason::Failed),
                None => VoiceCallEnd::ConnectionLost,
            };
            self.ended = true;
            return Some(VoiceCallUpdate::Ended(end));
        }
    }

    /// Hangs up. [`Self::next`] then reports the end, once the server freed the thread.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceCallError`] when the server did not take the request.
    pub async fn stop(&self) -> Result<(), VoiceCallError> {
        let input = OrchestrationStopVoiceCallInput {
            thread_id: self.thread_id.clone(),
            call_id: self.call_id.clone(),
        };
        let _: OrchestrationStopVoiceCallResult = self
            .connection
            .call(TAG_STOP, &input)
            .await
            .map_err(refusal)?;
        Ok(())
    }
}

impl Drop for VoiceCall {
    fn drop(&mut self) {
        if !self.ended {
            self.connection.cancel_stream(self.stream_id);
        }
    }
}

/// The typed error in a failed call's cause.
fn refusal(error: ClientError) -> VoiceCallError {
    let ClientError::Rpc(cause) = &error else {
        return error.into();
    };
    let reasons = cause.as_array().map_or(&[][..], Vec::as_slice);
    for reason in reasons {
        if reason["defect"]["name"] == "ConnServerNotSupported" {
            return VoiceCallError::UnsupportedServer;
        }
        match reason["error"]["_tag"].as_str() {
            Some("EnvironmentAuthorizationError") => return VoiceCallError::Forbidden,
            Some("OrchestrationVoiceCallError") => {
                if let Ok(refused) = serde_json::from_value(reason["error"].clone()) {
                    return VoiceCallError::Refused(refused);
                }
            }
            _ => {}
        }
    }
    error.into()
}

impl Connection {
    /// Starts a realtime voice call on `thread_id` with the caller's WebRTC `offer_sdp`
    /// (`orchestration.startVoiceCall`). Returns once the server holds the thread for it; the
    /// answer is the first [`VoiceCall::next`]. Ask only a server that advertises
    /// `capabilities.threadVoiceCalls`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceCallError`] when no call started. Without a live connection it fails at
    /// once rather than wait for one.
    pub async fn start_voice_call(
        &self,
        thread_id: &str,
        offer_sdp: String,
    ) -> Result<VoiceCall, VoiceCallError> {
        if offer_sdp.trim().is_empty() || offer_sdp.len() > MAX_OFFER_BYTES {
            return Err(VoiceCallError::InvalidOffer);
        }
        let input = OrchestrationStartVoiceCallInput {
            thread_id: thread_id.to_owned(),
            offer_sdp,
        };
        let payload = serde_json::to_value(&input).map_err(ClientError::from)?;
        let (stream_id, items) = self.live_stream(TAG_START, payload);
        // Built before the wait, so a caller that gives up here hangs up as well.
        let mut call = VoiceCall {
            connection: self.clone(),
            stream_id,
            thread_id: thread_id.to_owned(),
            call_id: String::new(),
            items,
            ended: false,
        };
        let error = match call.items.recv().await {
            Some(Ok(item)) => match serde_json::from_value(item) {
                Ok(OrchestrationVoiceCallItem::Accepted(accepted)) => {
                    call.call_id = accepted.call_id;
                    return Ok(call);
                }
                Ok(_) | Err(_) => {
                    return Err(
                        ClientError::Connection("unexpected voice call item".to_owned()).into(),
                    );
                }
            },
            Some(Err(error)) => refusal(error),
            None => ClientError::Connection("the connection was lost".to_owned()).into(),
        };
        call.ended = true;
        Err(error)
    }
}
