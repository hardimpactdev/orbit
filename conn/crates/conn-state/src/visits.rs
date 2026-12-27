//! How many timeline entries this thread of execution has gone over, for tests that prove work
//! does not grow with a thread's history. Counted in debug builds only.

#[cfg(debug_assertions)]
thread_local! {
    static ENTRIES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Notes that `count` entries are gone over.
#[inline]
pub fn entries(count: usize) {
    #[cfg(debug_assertions)]
    ENTRIES.set(ENTRIES.get() + count as u64);
    #[cfg(not(debug_assertions))]
    let _ = count;
}

/// The entries gone over on this thread so far; 0 in a release build.
#[must_use]
pub fn entries_so_far() -> u64 {
    #[cfg(debug_assertions)]
    return ENTRIES.get();
    #[cfg(not(debug_assertions))]
    0
}
