//! The names of the artifacts that move between the Hub and a node: Instance exports, seed archives, database dumps,
//! signed apps. The bytes take the bulk lane (`crates/bulk`); these names appear in orders, receipts and stored
//! records.

/// `<prefix>-in-<node>`: the place of what the Hub hands node `node`.
pub fn in_bucket(prefix: &str, node: &str) -> String {
    format!("{prefix}-in-{node}")
}

/// `<prefix>-out-<node>`: the place of what node `node` hands the Hub. A signing receipt names it.
pub fn out_bucket(prefix: &str, node: &str) -> String {
    format!("{prefix}-out-{node}")
}

/// A name a node hands an artifact over under: 8 to 64 letters, digits, `-` or `_`.
pub fn is_out_name(name: &str) -> bool {
    (8..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// What was stored: its size and SHA-256 (lowercase hex).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub bytes: u64,
    pub sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_plain_token() {
        assert!(is_out_name("transfer-1"));
        for bad in ["short", "a.b.c.d.e", "a/b/c/d/e", &"a".repeat(65)] {
            assert!(!is_out_name(bad), "{bad}");
        }
        assert_ne!(in_bucket("orbit", "a"), out_bucket("orbit", "a"));
    }
}
