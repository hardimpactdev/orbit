//! A live voice call on a provider thread: the client holds the media, the provider holds the
//! call, and only the SDP offer and answer pass through here.
//!
//! Nothing in this module carries a provider's own error text: it may quote SDP, ICE
//! credentials or a private URL, so a failure is one of a few fixed kinds.

use std::sync::Arc;

use conn_contract::{ModelSelection, ProviderThread};
use tokio::sync::{oneshot, watch};

use crate::RuntimePolicy;

/// The most bytes of SDP one side of a call may send.
pub const MAX_SDP_BYTES: usize = 64 * 1024;

/// An SDP offer or answer. It holds ICE credentials, so `Debug` never shows it. Clones share
/// the one text.
#[derive(Clone, PartialEq, Eq)]
pub struct Sdp(pub(crate) Arc<str>);

impl Sdp {
    pub fn new(sdp: String) -> Self {
        Self(sdp.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0.as_ref().to_owned()
    }
}

impl std::fmt::Debug for Sdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sdp(<redacted>)")
    }
}

/// A visible message of the thread, for the call to know what was said before it. `Debug` never
/// shows the text.
#[derive(Clone, PartialEq, Eq)]
pub struct CallMessage {
    pub role: CallRole,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallRole {
    User,
    Assistant,
}

impl CallRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

impl std::fmt::Debug for CallMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CallMessage({}, <hidden>)", self.role.as_str())
    }
}

/// Starts the id of the message whose run takes a voice turn.
const TURN_MESSAGE: &str = "message:voice-turn:";

/// The id of the message whose run takes `native_turn`, a turn the provider started on its own for
/// something said in a call ([`crate::ContinuationRequest::voice_turn`]). One turn has one id, so
/// a repeated request makes no second run.
pub fn turn_message_id(native_turn: &str) -> String {
    format!("{TURN_MESSAGE}{native_turn}")
}

/// The native turn a message made by [`turn_message_id`] stands for. Such a message is the
/// provider's own: check [`crate::TurnMessage::voice_turn`]'s other half before trusting an id.
pub fn message_turn(message_id: &str) -> Option<&str> {
    message_id
        .strip_prefix(TURN_MESSAGE)
        .filter(|turn| !turn.is_empty())
}

/// [`crate::Session::start_call`]'s input.
#[derive(Clone, Debug)]
pub struct StartCallInput {
    /// Unique in this process; [`crate::Session::stop_call`] names it.
    pub call: u64,
    pub provider_thread: ProviderThread,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub offer: Sdp,
    /// The thread's recent visible messages, oldest first. The provider takes the newest that
    /// fit its limits, and adds none of them to the thread.
    pub history: Vec<CallMessage>,
}

/// A call the provider answered.
#[derive(Debug)]
pub struct StartedCall {
    pub answer: Sdp,
    /// Resolves once, when the call is over for its owner. A slow provider may still have its
    /// last words then: [`Self::tail`]. A dropped sender means [`CallEnd::Lost`].
    pub ended: oneshot::Receiver<CallEnd>,
    /// Whether more of the call may come. [`CallTail::Closed`] already when `ended` resolves,
    /// unless the provider is slow. A dropped sender means [`CallTail::Closed`].
    pub tail: watch::Receiver<CallTail>,
}

/// What is left of a call after its end. It only moves down this list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallTail {
    /// The provider has yet to complete the last words, or to keep them for the next turn: text
    /// waits.
    Open,
    /// The provider took too long: text goes on. The last words may still come, so the next call
    /// cannot know them yet.
    Overdue,
    /// The session has sent every [`crate::ProviderEvent::Speech`] of the call.
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallEnd {
    /// [`crate::Session::stop_call`] ended it.
    Stopped,
    /// The provider closed it.
    Closed,
    /// The provider reported an error on it.
    Failed,
    /// The provider's process or session went away.
    Lost,
}

/// Why a call did not start. By then the provider holds nothing of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallFailure {
    /// This provider, or its installed version, has no voice calls.
    Unsupported,
    /// The native thread runs a turn, a goal or another call.
    Busy,
    /// No answer in time.
    TimedOut,
    /// [`crate::Session::stop_call`] ended it first.
    Stopped,
    Failed,
}
