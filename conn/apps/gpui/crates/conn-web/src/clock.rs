//! The kernel's monotonic clock, shared by every process on the machine.

/// Milliseconds of `CLOCK_MONOTONIC`. Unlike [`std::time::Instant`], whose epoch belongs to
/// one process's view, this value means the same instant in every process on the machine, so a
/// timestamp one process takes can be checked against the clock in another.
#[cfg(unix)]
#[must_use]
pub fn monotonic_clock_ms() -> u64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid, writable `timespec` for the duration of the call, and
    // `CLOCK_MONOTONIC` is a clock every supported Unix provides.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
    if status != 0 {
        return 0;
    }
    let secs = u64::try_from(now.tv_sec).unwrap_or(0);
    let millis = u64::try_from(now.tv_nsec / 1_000_000).unwrap_or(0);
    secs.saturating_mul(1_000).saturating_add(millis)
}

#[cfg(all(test, unix))]
mod tests {
    use super::monotonic_clock_ms;
    use std::time::Duration;

    #[test]
    fn the_monotonic_clock_moves_forward_with_time() {
        let first = monotonic_clock_ms();
        assert!(first > 0, "the clock reads");
        std::thread::sleep(Duration::from_millis(30));
        let second = monotonic_clock_ms();
        assert!(second >= first + 25, "{first} then {second}");
        assert!(second < first + 5_000, "no jump: {first} then {second}");
    }
}
