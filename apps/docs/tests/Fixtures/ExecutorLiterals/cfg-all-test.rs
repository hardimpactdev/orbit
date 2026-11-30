//! `cfg(all(test, ...))` holds only in a test build; `cfg(any(test, ...))` does not.

#[cfg(all(test, unix))]
fn only_in_tests() -> &'static str {
    "/etc/orbit/all-test"
}

#[cfg(any(test, unix))]
pub(crate) fn also_in_production() -> &'static str {
    "/etc/orbit/any-test"
}
