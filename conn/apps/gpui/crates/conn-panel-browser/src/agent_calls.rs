//! Agent requests being handled now (panel requests in `conn-app`, preview calls here), so an
//! update can wait for them before the app hands over.

use std::sync::atomic::{AtomicUsize, Ordering};

#[cfg(not(any(test, feature = "test-support")))]
static CALLS: AtomicUsize = AtomicUsize::new(0);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Each test thread counts its own calls, so parallel tests never see each other's.
    static CALLS: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
}

fn calls() -> &'static AtomicUsize {
    #[cfg(any(test, feature = "test-support"))]
    {
        CALLS.with(|calls| *calls)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        &CALLS
    }
}

/// Agent requests being handled now.
#[must_use]
pub fn in_flight() -> usize {
    calls().load(Ordering::Acquire)
}

/// Counts one agent request while it is handled; dropping it (also by unwinding) ends it.
#[derive(Debug)]
#[must_use = "the call counts only while the guard lives"]
pub struct AgentCallGuard {
    calls: &'static AtomicUsize,
}

impl AgentCallGuard {
    pub fn new() -> Self {
        let calls = calls();
        calls.fetch_add(1, Ordering::AcqRel);
        Self { calls }
    }
}

impl Default for AgentCallGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AgentCallGuard {
    fn drop(&mut self) {
        self.calls.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Forgets this thread's calls (tests).
#[cfg(any(test, feature = "test-support"))]
pub fn reset_for_test() {
    calls().store(0, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_guard_counts_until_dropped_or_unwound() {
        reset_for_test();
        let first = AgentCallGuard::new();
        let second = AgentCallGuard::new();
        assert_eq!(in_flight(), 2);
        drop(first);
        assert_eq!(in_flight(), 1);
        drop(second);
        assert_eq!(in_flight(), 0);
        let unwound = std::panic::catch_unwind(|| {
            let _guard = AgentCallGuard::new();
            assert_eq!(in_flight(), 1);
            panic!("the agent call failed");
        });
        assert!(unwound.is_err());
        assert_eq!(in_flight(), 0, "unwinding drops the guard");
    }
}
