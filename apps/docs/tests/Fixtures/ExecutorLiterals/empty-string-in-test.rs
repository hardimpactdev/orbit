//! An empty string inside a test, then a production sibling with an Orbit literal: the check fails the sibling.

#[test]
fn reads_nothing() {
    assert_eq!(String::new(), "", "an empty string");
}

pub(crate) fn sibling() -> &'static str {
    "/etc/orbit/sibling"
}
