//! A live voice call on a provider thread: the client holds the media, the provider holds the
//! call, and only the SDP offer and answer pass through here.
//!
//! Nothing in this module carries a provider's own error text: it may quote SDP, ICE
//! credentials or a private URL, so a failure is one of a few fixed kinds.

use std::sync::Arc;

use conn_contract::{ModelSelection, ProviderThread};
use tokio::sync::oneshot;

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

/// [`crate::Session::start_call`]'s input.
#[derive(Clone, Debug)]
pub struct StartCallInput {
    /// Unique in this process; [`crate::Session::stop_call`] names it.
    pub call: u64,
    pub provider_thread: ProviderThread,
    pub model_selection: ModelSelection,
    pub runtime_policy: RuntimePolicy,
    pub offer: Sdp,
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
