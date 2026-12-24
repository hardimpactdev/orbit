//! What the server's retention decided about each thread, for a provider that keeps files per
//! thread. The engine alone decides (`conn_engine::retention_evidence`); a provider only acts
//! on it and never works out an expiry of its own.

/// One pass of the retention rules over every thread the server's stores hold.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RetentionEvidence {
    /// The start of the retention window: older generated data is stale.
    pub cutoff_ms: i64,
    pub threads: Vec<ThreadRetention>,
}

/// The evidence for one thread. A thread without any is unknown, never expired.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadRetention {
    pub thread_id: String,
    /// Grows with each expiry, so an expiry read earlier is told from a later one.
    pub generation: u64,
    pub state: RetentionState,
    /// When its history was last pruned.
    pub pruned_at_ms: Option<i64>,
    /// Every provider conversation it used, also under instances it has since left.
    pub conversations: Vec<NativeConversation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetentionState {
    /// Recent, working, drafting or pinned, or an ancestor of such a thread: nothing of it goes.
    Protected,
    /// Kept and resumable, but quiet for longer than the window: only stale generated data goes.
    Quiet,
    /// Settled or archived past the window, and its history is pruned already.
    Expired,
    /// Its delete is committed.
    Deleted,
}

impl RetentionState {
    /// Whether the thread never resumes its provider conversations again.
    #[must_use]
    pub fn is_gone(self) -> bool {
        matches!(self, Self::Expired | Self::Deleted)
    }
}

/// A conversation as its provider instance names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NativeConversation {
    pub provider_instance_id: String,
    pub native_id: String,
}
