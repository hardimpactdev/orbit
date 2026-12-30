//! A live voice call on a provider thread: the client holds the media, the provider holds the
//! call, and only the SDP offer and answer pass through here.
//!
//! Nothing in this module carries a provider's own error text: it may quote SDP, ICE
//! credentials or a private URL, so a failure is one of a few fixed kinds.

use std::sync::Arc;

use conn_contract::{ModelSelection, ProviderThread};
use conn_support::ids::join_id;
use serde_json::Value;
use tokio::sync::oneshot;

use crate::{BoxFuture, RuntimePolicy};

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

/// Who said a [`HistoryText`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    User,
    Assistant,
}

/// One message of the visible conversation, as a call may start from it. `Debug` never shows
/// what was said.
#[derive(Clone, PartialEq, Eq)]
pub struct HistoryText {
    pub speaker: Speaker,
    pub text: String,
}

impl HistoryText {
    /// What `item`, a stored turn item, says in the conversation of the app thread
    /// `thread_id`: what the person wrote or said, and what the assistant answered. `None` for
    /// everything else: tools, reasoning, wakes and other text that the server or an agent
    /// sent, messages never delivered, and items of another thread. Attachments and the
    /// context that a client adds to a message are left out.
    pub fn of(item: &Value, thread_id: &str) -> Option<Self> {
        if item["threadId"] != thread_id || item["textOmitted"] == true {
            return None;
        }
        let speaker = match item["type"].as_str()? {
            "user_message"
                if item["createdBy"] == "user"
                    && item["idleCompaction"].is_null()
                    && item["workflowScript"] != true
                    && !matches!(item["status"].as_str(), Some("pending" | "cancelled")) =>
            {
                Speaker::User
            }
            "assistant_message" => Speaker::Assistant,
            _ => return None,
        };
        let text = item["text"]
            .as_str()
            .filter(|text| !text.trim().is_empty())?;
        Some(Self {
            speaker,
            text: text.to_owned(),
        })
    }
}

impl std::fmt::Debug for HistoryText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}(<{} bytes>)", self.speaker, self.text.len())
    }
}

/// The conversation a call starts from, read when the provider is about to send its offer. By
/// then the thread's last call has ended for the provider too, and everything said in it has
/// been sent on, so the newest messages are there.
#[derive(Clone)]
pub struct History(Arc<dyn Fn() -> BoxFuture<'static, Option<Vec<HistoryText>>> + Send + Sync>);

impl History {
    pub fn new(
        read: impl Fn() -> BoxFuture<'static, Option<Vec<HistoryText>>> + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(read))
    }

    /// The newest messages, oldest first. The provider takes what fits. `None` when they
    /// cannot be read: the call does not start.
    pub fn read(&self) -> BoxFuture<'static, Option<Vec<HistoryText>>> {
        (self.0)()
    }
}

/// A history that is known already.
impl From<Vec<HistoryText>> for History {
    fn from(texts: Vec<HistoryText>) -> Self {
        Self::new(move || {
            let texts = texts.clone();
            Box::pin(async move { Some(texts) })
        })
    }
}

impl std::fmt::Debug for History {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("History(<not read>)")
    }
}

/// Marks the ids of what was said in a call.
const VOICE: &str = "voice";

/// The id of the `kind` row (`message`, `turn-item`) of one transcript segment. A segment is
/// the provider's `item` of one realtime `session` on one native `thread`.
pub fn speech_id(kind: &str, driver: &str, thread: &str, session: &str, item: &str) -> String {
    join_id(kind, &["provider", driver, VOICE, thread, session, item])
}

/// Whether [`speech_id`] made this row id: the row belongs to a call, so to no run.
pub fn is_speech(id: &str) -> bool {
    id.split(':').nth(3) == Some(VOICE)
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
    pub history: History,
}

/// A call the provider answered.
#[derive(Debug)]
pub struct StartedCall {
    pub answer: Sdp,
    /// Resolves once, when the provider holds the call no longer. A dropped sender means
    /// [`CallEnd::Lost`].
    pub ended: oneshot::Receiver<CallEnd>,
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
