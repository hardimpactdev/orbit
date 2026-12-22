//! Agent requests being handled now (panel requests in `conn-app`, preview calls here), so an
//! update can wait for them before the app hands over.
//!
//! A call counts from its admission until its reply was sent. When an update hands over, the
//! app switches admission to draining ([`begin_drain`]): new calls are refused with
//! [`DRAINING_MESSAGE`] (the refusal's own reply still counts while it goes out), and the app
//! waits for [`in_flight`] to reach zero before it lets go of its tabs. A handover that is called
//! off opens admission again ([`reopen`]).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The answer to an agent call that arrives while Commander hands over to its update.
pub const DRAINING_MESSAGE: &str =
    "Commander is switching to its update right now. Try again in a few seconds.";

struct Admission {
    calls: AtomicUsize,
    draining: AtomicBool,
}

impl Admission {
    const fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            draining: AtomicBool::new(false),
        }
    }
}

#[cfg(not(any(test, feature = "test-support")))]
static ADMISSION: Admission = Admission::new();

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Each test thread counts its own calls, so parallel tests never see each other's.
    static ADMISSION: &'static Admission = Box::leak(Box::new(Admission::new()));
}

fn admission() -> &'static Admission {
    #[cfg(any(test, feature = "test-support"))]
    {
        ADMISSION.with(|admission| *admission)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        &ADMISSION
    }
}

fn calls() -> &'static AtomicUsize {
    &admission().calls
}

/// Admits one agent call unless admission drains for a handover. The guard counts it until it
/// is dropped, after its reply was sent.
#[must_use]
pub fn try_admit() -> Option<AgentCallGuard> {
    let admission = admission();
    // Counted before the check, so a drain that starts now either refuses this call or waits
    // for it: never neither.
    let guard = AgentCallGuard::new();
    (!admission.draining.load(Ordering::Acquire)).then_some(guard)
}

/// Refuses new agent calls from now on ([`DRAINING_MESSAGE`]); calls already admitted go on.
pub fn begin_drain() {
    admission().draining.store(true, Ordering::Release);
}

/// Admits agent calls again: the handover was called off.
pub fn reopen() {
    admission().draining.store(false, Ordering::Release);
}

/// Whether new agent calls are refused.
#[must_use]
pub fn draining() -> bool {
    admission().draining.load(Ordering::Acquire)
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

/// Forgets this thread's calls and opens its admission (tests).
#[cfg(any(test, feature = "test-support"))]
pub fn reset_for_test() {
    calls().store(0, Ordering::Release);
    reopen();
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

    #[test]
    fn a_drain_refuses_new_calls_and_keeps_admitted_ones_until_they_end() {
        reset_for_test();
        let running = try_admit().expect("admitted while open");
        begin_drain();
        assert!(draining());
        assert!(try_admit().is_none(), "refused while draining");
        assert_eq!(in_flight(), 1, "the refused call is not counted");
        drop(running);
        assert_eq!(in_flight(), 0);
        reopen();
        let admitted = try_admit();
        assert!(admitted.is_some(), "admitted again once reopened");
    }
}
