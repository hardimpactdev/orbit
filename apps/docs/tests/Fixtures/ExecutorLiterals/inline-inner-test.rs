//! An inline module made a test by its inner attribute, then a production sibling: only the sibling fails.

mod checks {
    #![cfg(test)]

    #[test]
    fn names_a_fixture() {
        assert_eq!("ORBIT_INNER", "ORBIT_INNER", "a test fixture");
    }
}

pub(crate) fn sibling() -> &'static str {
    "/etc/orbit/after-inner"
}
