//! The app-wide clock of the user's last input: a key, a pointer button, a pointer move, a scroll
//! or IME text in a GPUI window, or a mouse button or key a web surface reported
//! (`SurfaceEvent::UserInput`). Conn's idle-gated auto-reload reads it; nothing here
//! is ever reset to "idle".

use std::sync::{LockResult, Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[cfg(not(any(test, feature = "test-support")))]
static LAST_INPUT: Mutex<Option<Instant>> = Mutex::new(None);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// Each test has its own user.
    static LAST_INPUT: &'static Mutex<Option<Instant>> = Box::leak(Box::default());
    static PASSED: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// Lets `time` pass on this test's clock.
#[cfg(any(test, feature = "test-support"))]
pub fn pass_for_test(time: Duration) {
    PASSED.set(PASSED.get() + time);
}

/// `at` on the clock this module counts by.
fn on_clock(at: Instant) -> Instant {
    #[cfg(any(test, feature = "test-support"))]
    let at = at + PASSED.get();
    at
}

fn last_input() -> LockResult<MutexGuard<'static, Option<Instant>>> {
    #[cfg(any(test, feature = "test-support"))]
    let last = LAST_INPUT.with(|last| *last);
    #[cfg(not(any(test, feature = "test-support")))]
    let last = &LAST_INPUT;
    last.lock()
}

/// Records user input now.
pub fn note_user_input() {
    note_user_input_at(on_clock(Instant::now()));
}

/// Records user input at `at`, keeping the latest when an older one arrives late.
pub fn note_user_input_at(at: Instant) {
    if let Ok(mut last) = last_input() {
        match *last {
            Some(seen) if seen >= at => {}
            _ => *last = Some(at),
        }
    }
}

/// When the user last gave input, if ever recorded (and the clock is readable).
#[must_use]
pub fn last_user_input() -> Option<Instant> {
    last_input().ok().and_then(|last| *last)
}

/// How long the user has given no input, as of `now`. `None` when no input was ever recorded or
/// the clock is unreadable: callers must treat that as "not idle".
#[must_use]
pub fn idle_for(now: Instant) -> Option<Duration> {
    last_user_input().map(|last| on_clock(now).saturating_duration_since(last))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_clock_only_moves_forward() {
        let start = Instant::now();
        note_user_input_at(start + Duration::from_secs(5));
        note_user_input_at(start + Duration::from_secs(1));
        let last = last_user_input().expect("recorded");
        assert!(last >= start + Duration::from_secs(5));
        assert_eq!(
            idle_for(start + Duration::from_secs(3)),
            Some(Duration::ZERO),
            "a now before the last input saturates at zero"
        );
    }
}
