//! The error codes an agent answers with.
//!
//! A failed action's code is one of the agent's own words, and callers branch on it. Its text is not: it may quote what the order
//! held. So who must not repeat the text needs to know a code when it sees one ([`is_action_code`]).
//!
//! `action_codes.txt` is made from the agent's sources. The agent's test `action_codes` fails while a code is missing there, and
//! writes the file with `ORBIT_WRITE_ACTION_CODES=1`.

/// Every code, one on each line, sorted.
pub const ACTION_CODES: &str = include_str!("action_codes.txt");

/// Whether `code` is one of the agent's. The Hub and its agents are updated together.
#[must_use]
pub fn is_action_code(code: &str) -> bool {
    !code.is_empty() && ACTION_CODES.lines().any(|known| known == code)
}
