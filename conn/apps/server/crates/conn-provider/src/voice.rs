//! A realtime voice call on a provider's native thread: what the engine asks a [`Session`]
//! for, and what the session reports back.
//!
//! Signaling is transient. An SDP travels in [`Sdp`], which never prints its text, and call
//! events have their own channel, apart from the [`ProviderEvent`]s the engine stores.
//!
//! [`Session`]: crate::Session
//! [`ProviderEvent`]: crate::ProviderEvent

use std::{sync::Arc, time::Duration};

use conn_contract::{ModelSelection, ProviderThread, ThreadId};
use tokio::{
    sync::{Notify, mpsc},
    time::Instant,
};

use crate::RuntimePolicy;

/// [`ContinuationRequest::delivery`] of a turn the provider already started for a voice call:
/// its run shows that turn and never prompts the provider.
///
/// [`ContinuationRequest::delivery`]: crate::ContinuationRequest::delivery
pub const VOICE_DELIVERY: &str = "voice";

/// The longest SDP offer or answer, in bytes. An audio call with one data channel needs a few
/// KiB.
pub const MAX_SDP_BYTES: usize = 64 * 1024;

/// The most seed items of a call, and their total text in estimated tokens (Codex's limits for
/// `initialItems`).
pub const MAX_SEED_ITEMS: usize = 128;
pub const MAX_SEED_TOKENS: usize = 8_192;

/// From the acceptance of a call to its answer: opening the session, loading the thread, its
/// settings, the start and the negotiation. One clock for all of it.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(45);

/// How long a finished call's session stays at least, for what the provider still commits.
pub const LINGER: Duration = Duration::from_secs(1);

/// How long an input the provider accepted may take to become a turn after the call ended.
pub const WORK_TIMEOUT: Duration = Duration::from_secs(30);

/// Codex's estimate of a text's tokens: four bytes each, rounded up.
pub fn estimated_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// A session description. It names network addresses and keys, so it never prints.
#[derive(Clone, PartialEq, Eq)]
pub struct Sdp(String);

impl Sdp {
    /// `None` for a blank or oversized description.
    pub fn new(sdp: String) -> Option<Self> {
        (!sdp.trim().is_empty() && sdp.len() <= MAX_SDP_BYTES).then_some(Self(sdp))
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for Sdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sdp(<redacted>)")
    }
}

/// Who said a [`SeedItem`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speaker {
    User,
    Assistant,
}

impl Speaker {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// One recent visible message a call starts with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedItem {
    pub role: Speaker,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct StartVoiceInput {
    pub thread_id: ThreadId,
    pub provider_thread: ProviderThread,
    pub offer: Sdp,
    /// Oldest first, within [`MAX_SEED_ITEMS`] and [`MAX_SEED_TOKENS`].
    pub seed: Vec<SeedItem>,
    pub model_selection: ModelSelection,
    /// Turns the call starts by itself run with this policy.
    pub runtime_policy: RuntimePolicy,
    /// Without an answer by then the call ends ([`SETUP_TIMEOUT`]).
    pub deadline: Instant,
}

/// Why a call ended. No provider text: it can quote the signaling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceEnd {
    HungUp,
    /// The provider closed the call by itself.
    Closed,
    TimedOut,
    Unsupported,
    /// The provider process or its session went away.
    ProviderLost,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceEvent {
    Answer(Sdp),
    /// The last event. The native thread is free again when it is sent.
    Ended(VoiceEnd),
}

/// Why a session starts no call. The thread is as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceRefusal {
    /// A turn, a goal or another call has the native thread.
    Busy,
    Unsupported,
    /// The native thread could not be made ready.
    Unavailable,
}

/// A call the session accepted. It is still being set up: its answer comes as an event.
/// Dropping `events` hangs up, also during set-up.
#[derive(Debug)]
pub struct VoiceCall {
    pub events: mpsc::Receiver<VoiceEvent>,
    /// Hangs up. A second notification changes nothing.
    pub hang_up: Arc<Notify>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_sdp_is_bounded_and_never_prints() {
        let sdp = Sdp::new("v=0\r\na=ice-pwd:synthetic\r\n".into()).unwrap();
        assert_eq!(sdp.expose(), "v=0\r\na=ice-pwd:synthetic\r\n");
        let event = format!("{:?}", VoiceEvent::Answer(sdp));
        assert!(!event.contains("synthetic"), "{event}");
        assert!(Sdp::new(" \r\n".into()).is_none());
        assert!(Sdp::new("v".repeat(MAX_SDP_BYTES)).is_some());
        assert!(Sdp::new("v".repeat(MAX_SDP_BYTES + 1)).is_none());
    }
}
