//! Orbit documents shown in the Files panel.
//!
//! An agent links an Orbit Project document as `orbit://document/<project>/<entry>` (Hub writes
//! these links; `orbit-dev://`, `conn://` and `conn-dev://` name the same document). Clicking
//! one opens the document read-only in the Files panel as its own right-panel tab
//! ([`crate::PanelSurface::OrbitDocument`]). The tab needs no thread or workspace: the document
//! is read from the Orbit Gateway, not from a Conn Server.
//!
//! This module holds the reference a tab names and the text its read-only header shows. Fetching
//! lives in `conn-orbit`; drawing in the Files panel.

use std::fmt;

/// The longest Project slug Hub accepts (`^[A-Za-z0-9_-]{1,63}$`).
const MAX_PROJECT_LEN: usize = 63;

/// One Orbit Project document: the Project (a slug or a positive numeric id, as written in the
/// link) and the entry id within it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OrbitDocumentRef {
    project: String,
    entry: u64,
}

impl OrbitDocumentRef {
    /// The document `entry` of `project`, or `None` when either is not one Hub could name: the
    /// project must match `^[A-Za-z0-9_-]{1,63}$` and the entry must be positive.
    #[must_use]
    pub fn new(project: &str, entry: u64) -> Option<Self> {
        (is_project(project) && entry > 0).then(|| Self {
            project: project.to_owned(),
            entry,
        })
    }

    /// Reads the two path segments of a document link: `project` as written and `entry` as a
    /// positive decimal integer without a leading zero or sign.
    #[must_use]
    pub fn parse(project: &str, entry: &str) -> Option<Self> {
        let digits = entry.as_bytes();
        if digits.is_empty() || digits[0] == b'0' || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        Self::new(project, entry.parse().ok()?)
    }

    /// The Project slug or numeric id the link names.
    #[must_use]
    pub fn project(&self) -> &str {
        &self.project
    }

    /// The entry id within the Project.
    #[must_use]
    pub fn entry(&self) -> u64 {
        self.entry
    }

    /// The canonical deep link, `orbit://document/<project>/<entry>`.
    #[must_use]
    pub fn deep_link(&self) -> String {
        format!("orbit://document/{}/{}", self.project, self.entry)
    }

    /// The tab title before the document has loaded: `orbit/341`.
    #[must_use]
    pub fn short_title(&self) -> String {
        format!("{}/{}", self.project, self.entry)
    }
}

impl fmt::Display for OrbitDocumentRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.project, self.entry)
    }
}

fn is_project(value: &str) -> bool {
    (1..=MAX_PROJECT_LEN).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// What the read-only header of an open Orbit document says: `orbit · Plans/Guide.md · rev 3`.
/// The path is the document's path in the Project (its folders and name); without one the name
/// stands in, and without either the entry reference does.
#[must_use]
pub fn orbit_document_header(
    reference: &OrbitDocumentRef,
    path: Option<&str>,
    revision: Option<u64>,
) -> String {
    let path = path
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map_or_else(|| format!("#{}", reference.entry()), str::to_owned);
    match revision {
        Some(revision) => format!("{} · {path} · rev {revision}", reference.project()),
        None => format!("{} · {path}", reference.project()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_slugs_and_numeric_projects_with_positive_entries() {
        let doc = OrbitDocumentRef::parse("orbit", "341").expect("a document");
        assert_eq!((doc.project(), doc.entry()), ("orbit", 341));
        assert_eq!(doc.deep_link(), "orbit://document/orbit/341");
        assert_eq!(doc.short_title(), "orbit/341");
        assert_eq!(doc.to_string(), "orbit/341");
        assert!(OrbitDocumentRef::parse("42", "1").is_some());
        assert!(OrbitDocumentRef::parse("my_project-2", "9").is_some());
        assert!(OrbitDocumentRef::parse(&"a".repeat(63), "1").is_some());
    }

    #[test]
    fn refuses_what_hub_could_not_name() {
        for (project, entry) in [
            ("orbit", "0"),
            ("orbit", "-1"),
            ("orbit", "+1"),
            ("orbit", "01"),
            ("orbit", "1.5"),
            ("orbit", ""),
            ("orbit", "99999999999999999999999"),
            ("", "1"),
            ("orb it", "1"),
            ("orbit/x", "1"),
            ("..", "1"),
            ("%2e", "1"),
        ] {
            assert_eq!(
                OrbitDocumentRef::parse(project, entry),
                None,
                "{project:?} {entry:?}"
            );
        }
        assert_eq!(OrbitDocumentRef::parse(&"a".repeat(64), "1"), None);
        assert_eq!(OrbitDocumentRef::new("orbit", 0), None);
    }

    #[test]
    fn the_header_names_project_path_and_revision() {
        let doc = OrbitDocumentRef::parse("orbit", "341").expect("a document");
        assert_eq!(
            orbit_document_header(
                &doc,
                Some(
                    "Orbit - Hub and Commander implementation plan/Migration orchestrator guide.md"
                ),
                Some(1)
            ),
            "orbit · Orbit - Hub and Commander implementation plan/Migration orchestrator guide.md · rev 1"
        );
        assert_eq!(orbit_document_header(&doc, None, None), "orbit · #341");
        assert_eq!(
            orbit_document_header(&doc, Some("  "), Some(2)),
            "orbit · #341 · rev 2"
        );
    }
}
