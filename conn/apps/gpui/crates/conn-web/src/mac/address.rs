//! The main frame's address, and the document it last committed.
//!
//! The shown address follows every `load_url`, address change and load end, so it can name a
//! document that has not committed yet (or never will: a cancelled navigation). The committed
//! document changes only when a new main-frame document commits (`on_load_start`), once per
//! commit, including a reload of the same URL, and never for a same-document `pushState` or hash
//! change. Whatever a document declared (its favicon) is labelled with the committed document, and
//! dropped once another one committed.

use std::sync::{Mutex, PoisonError};

/// A committed main-frame document: its generation (raised once per commit) and its URL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CommittedDocument {
    /// `0` before the first commit.
    pub(crate) generation: u64,
    pub(crate) url: String,
}

/// The main frame's shown address and its committed document.
#[derive(Debug, Default)]
pub(crate) struct MainFrameAddress {
    shown: Mutex<String>,
    committed: Mutex<CommittedDocument>,
}

impl MainFrameAddress {
    pub(crate) fn new(url: &str) -> Self {
        Self {
            shown: Mutex::new(url.to_owned()),
            committed: Mutex::new(CommittedDocument::default()),
        }
    }

    /// The shown address.
    pub(crate) fn url(&self) -> String {
        self.shown
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Shows `url`: a requested load (which may never commit), an address change or a load end.
    /// The committed document stays as it is.
    pub(crate) fn show(&self, url: &str) {
        url.clone_into(&mut self.shown.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// A new main-frame document committed at `url`: the next generation.
    pub(crate) fn commit(&self, url: &str) -> CommittedDocument {
        let mut committed = self
            .committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        committed.generation += 1;
        url.clone_into(&mut committed.url);
        committed.clone()
    }

    /// The document committed last.
    pub(crate) fn committed(&self) -> CommittedDocument {
        self.committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether `generation` is still the committed document.
    pub(crate) fn is_committed(&self, generation: u64) -> bool {
        self.committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .generation
            == generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "https://a.test/";
    const B: &str = "https://b.test/";

    #[test]
    fn an_icon_started_for_a_document_is_dropped_once_another_commits() {
        let address = MainFrameAddress::new("about:blank");
        let declared = address.commit(A);
        assert_eq!(declared.url, A);
        assert!(address.is_committed(declared.generation));

        // Another URL commits while the icon downloads.
        address.commit(B);
        assert!(!address.is_committed(declared.generation), "cross-URL");

        // A reload of the same URL is a new document too.
        let declared = address.commit(A);
        let reloaded = address.commit(A);
        assert_eq!(reloaded.url, declared.url);
        assert_ne!(reloaded.generation, declared.generation);
        assert!(
            !address.is_committed(declared.generation),
            "same-URL reload"
        );
        assert!(address.is_committed(reloaded.generation));
    }

    #[test]
    fn requests_and_address_changes_never_relabel_or_drop_the_committed_document() {
        let address = MainFrameAddress::new("about:blank");
        let declared = address.commit(A);
        // `load_url` before its commit, and a navigation that is then cancelled.
        address.show(B);
        assert_eq!(address.url(), B, "the shown address follows the request");
        assert_eq!(
            address.committed(),
            declared,
            "a request that has not committed never names the icon"
        );
        assert!(address.is_committed(declared.generation), "the icon stays");
        // A same-document `pushState` or hash change.
        address.show("https://a.test/#later");
        assert_eq!(address.committed(), declared);
        assert!(address.is_committed(declared.generation));
    }
}
