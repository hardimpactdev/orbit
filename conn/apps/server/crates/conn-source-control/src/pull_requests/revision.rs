//! The exact comparison a pull request shows: its base and head commits.
//!
//! A diff page, an expanded file and a review all bind to one `(baseSha, headSha)` pair.
//! A push to the head or to the base branch makes a new pair, and every read or write
//! that names the old pair is refused.

use super::{Client, Error, Lookup};
use serde_json::Value;

/// One pull request revision: the base and head commit SHAs, lowercase.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Revision {
    pub base: String,
    pub head: String,
}

/// A full commit SHA: 40 (SHA-1) or 64 (SHA-256) hex digits.
pub fn is_full_sha(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn malformed() -> Error {
    Error::Failed("The expected base and head were not full commit SHAs.".into())
}

impl Revision {
    /// Both SHAs, checked and lowercased.
    pub fn new(base: &str, head: &str) -> Result<Self, Error> {
        if !is_full_sha(base) || !is_full_sha(head) {
            return Err(malformed());
        }
        Ok(Self {
            base: base.to_ascii_lowercase(),
            head: head.to_ascii_lowercase(),
        })
    }

    /// The caller's expected `baseSha` and `headSha`: both or neither.
    pub fn expected(input: &Value) -> Result<Option<Self>, Error> {
        let field = |key: &str| match input.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(sha)) => Ok(Some(sha.as_str())),
            Some(_) => Err(malformed()),
        };
        match (field("baseSha")?, field("headSha")?) {
            (None, None) => Ok(None),
            (Some(base), Some(head)) => Self::new(base, head).map(Some),
            _ => Err(Error::Failed(
                "Name both the expected base and head, or neither.".into(),
            )),
        }
    }

    /// Refuses a revision that is not the one the caller named.
    pub fn require(&self, expected: Option<&Self>) -> Result<(), Error> {
        match expected {
            Some(expected) if expected != self => Err(Error::Failed(format!(
                "The pull request changed: it now compares {} with {}, not {} with {}. Reload it first.",
                self.base, self.head, expected.base, expected.head
            ))),
            _ => Ok(()),
        }
    }

    /// The cache and cursor form: `base...head`.
    pub fn key(&self) -> String {
        format!("{}...{}", self.base, self.head)
    }
}

/// A diff page cursor: the page and the revision it belongs to, `page.base.head`.
pub(super) fn cursor(page: u32, revision: &Revision) -> String {
    format!("{page}.{}.{}", revision.base, revision.head)
}

/// Reads a cursor that `cursor` handed out.
pub(super) fn parse_cursor(cursor: &str) -> Option<(u32, Revision)> {
    let mut parts = cursor.split('.');
    let page = parts.next()?;
    let (base, head) = (parts.next()?, parts.next()?);
    if parts.next().is_some()
        || page.is_empty()
        || page.len() > 7
        || page.starts_with('0')
        || !page.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let revision = Revision::new(base, head).ok()?;
    // Only the lowercase form is handed out.
    if revision.base != base || revision.head != head {
        return None;
    }
    Some((page.parse().ok()?, revision))
}

impl Client {
    /// The pull request's current base and head, from its REST record.
    pub async fn revision(&self, lookup: &Lookup) -> Result<Revision, Error> {
        let raw = self.rest(&lookup.path()).await?;
        let sha = |pointer: &str| raw.pointer(pointer).and_then(Value::as_str).unwrap_or("");
        Revision::new(sha("/base/sha"), sha("/head/sha")).map_err(|_| {
            Error::Failed(format!(
                "Pull request #{} reported no usable base and head revisions.",
                lookup.number
            ))
        })
    }

    /// Confirms the pull request still compares `revision` after a read that the host
    /// cannot pin to a commit, so the read never mixes two revisions.
    pub(super) async fn still_at(&self, lookup: &Lookup, revision: &Revision) -> Result<(), Error> {
        let now = self.revision(lookup).await?;
        if now == *revision {
            Ok(())
        } else {
            Err(Error::Failed(format!(
                "The pull request changed while it was read: it now compares {} with {}. Reload it.",
                now.base, now.head
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn expected_pairs_are_whole_and_well_formed() {
        let a = "a".repeat(40);
        let b = "B".repeat(40);
        assert_eq!(Revision::expected(&json!({})).expect("none"), None);
        assert_eq!(
            Revision::expected(&json!({"baseSha":null,"headSha":null})).expect("none"),
            None
        );
        let pair = Revision::expected(&json!({"baseSha":a,"headSha":b}))
            .expect("pair")
            .expect("some");
        assert_eq!(pair.head, "b".repeat(40), "lowercased");
        for bad in [
            json!({"baseSha":a}),
            json!({"headSha":a}),
            json!({"baseSha":a,"headSha":"1234567"}),
            json!({"baseSha":"g".repeat(40),"headSha":a}),
            json!({"baseSha":a,"headSha":7}),
            json!({"baseSha":"","headSha":a}),
            json!({"baseSha":"a".repeat(41),"headSha":a}),
        ] {
            assert!(Revision::expected(&bad).is_err(), "{bad}");
        }
        assert!(Revision::new(&"a".repeat(64), &a).is_ok(), "SHA-256");
    }

    #[test]
    fn cursors_carry_their_revision_and_refuse_anything_else() {
        let revision = Revision::new(&"a".repeat(40), &"b".repeat(40)).expect("pair");
        let next = cursor(2, &revision);
        assert_eq!(parse_cursor(&next), Some((2, revision.clone())));
        for bad in [
            "2".to_owned(),
            "0".to_owned(),
            format!("0.{}.{}", revision.base, revision.head),
            format!("02.{}.{}", revision.base, revision.head),
            format!("2.{}", revision.base),
            format!("2.{}.{}.x", revision.base, revision.head),
            format!("2.{}.{}", revision.base.to_uppercase(), revision.head),
            format!("2.{}.1234567", revision.base),
            format!("12345678.{}.{}", revision.base, revision.head),
        ] {
            assert_eq!(parse_cursor(&bad), None, "{bad}");
        }
    }
}
