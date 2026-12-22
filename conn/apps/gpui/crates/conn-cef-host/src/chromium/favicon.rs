//! Which bound document a favicon, or a same-document address change, belongs to.
//!
//! Two streams reach the backend's FIFO arrival queue for every committed main-frame document:
//! the view's commit (`on_document_commit`: a generation and the committed URL) and the renderer's
//! binding (`Bound` with the context nonce, or `BindFailed`). Each stream is in commit order, but
//! they interleave freely: a document's binding can arrive before or after its commit, and its
//! icon (labelled with the commit's generation) before its binding. The k-th commit and the k-th
//! binding are the same document, so they are paired first in, first out.
//!
//! An icon is reported only for a pairing that is certain:
//!
//! - **Single slot.** A commit pairs with a binding only if it was the only one of its stream
//!   waiting. Two commits waiting at once, or two bindings, cannot be told apart (a same-URL
//!   reload looks the same), so every one of them is poisoned: its generation is retired and
//!   whatever it pairs with stays uncorrelated. The pairing count still advances, so the next
//!   unambiguous document correlates again.
//! - **Matching.** A pair correlates only if both name the same URL, the commit's generation was
//!   not retired, and the binding is still the live newest one. A binding that failed
//!   (`BindFailed`) or was released before its commit never correlates.
//! - **Retirement.** A generation is retired once another document committed or bound in its
//!   place, or its document was released; nothing of a retired generation is ever reported.
//! - **Credential lock.** From [`DocumentFavicons::lock`] on, no icon is reported, and the one
//!   waiting is dropped. Unlocking early replays nothing: only icons that arrive afterwards are
//!   reported. A new document's binding ends the lock; if the locked document was never
//!   correlated, every commit and binding still waiting is poisoned, since one of them may be its
//!   own. Until then, only an icon of a commit newer than the (correlated) locked document may
//!   wait for its binding: it can never be the locked document's.
//!
//! An address change (`on_document_address_change`: the committed generation when the address
//! was shown, and the URL) follows the same rules, except that its URL may differ from the
//! commit's (a `#/...` route or `pushState`): it is reported for the live, correlated, unlocked
//! document of its generation, and the latest one waits while that document is not named yet.
//! The registry checks the origin.

use conn_web_proto::{DocumentId, FaviconPng};
use std::collections::VecDeque;

/// How many unpaired commits or bindings are kept. More means a stream lost entries; the oldest
/// (poisoned) ones are then forgotten.
const MAX_UNPAIRED: usize = 16;

/// An icon to report.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Reported {
    pub(super) document: DocumentId,
    pub(super) url: String,
    pub(super) png: FaviconPng,
}

/// The newest binding the renderer reported.
#[derive(Debug)]
struct Latest {
    nonce: String,
    url: String,
    /// The commit it was paired with, once certain.
    generation: Option<u64>,
    released: bool,
    /// The registry's name for it, once given.
    document: Option<DocumentId>,
}

/// A commit with no binding yet.
#[derive(Debug)]
struct Commit {
    generation: u64,
    url: String,
    poisoned: bool,
}

/// A binding (or a failed one, without nonce) with no commit yet.
#[derive(Debug)]
struct Binding {
    nonce: Option<String>,
    url: String,
    poisoned: bool,
}

/// An icon waiting for its document.
#[derive(Debug)]
enum Waiting {
    /// Its commit has no binding yet.
    PreCommit {
        generation: u64,
        url: String,
        png: FaviconPng,
    },
    /// Its binding is correlated but the registry has not named it yet.
    Bound {
        nonce: String,
        generation: u64,
        url: String,
        png: FaviconPng,
    },
}

impl Waiting {
    fn generation(&self) -> u64 {
        match self {
            Self::PreCommit { generation, .. } | Self::Bound { generation, .. } => *generation,
        }
    }
}

/// One page's favicon correlation (see the module documentation).
#[derive(Debug, Default)]
pub(super) struct DocumentFavicons {
    /// The newest commit's generation.
    view_generation: u64,
    /// Every generation up to this one is retired.
    retired: u64,
    commits: VecDeque<Commit>,
    bindings: VecDeque<Binding>,
    latest: Option<Latest>,
    waiting: Option<Waiting>,
    /// Credential-locked, with the locked document's generation if it was correlated.
    locked: Option<Option<u64>>,
    /// The newest address change of a document not named yet: its generation and URL.
    address: Option<(u64, String)>,
}

/// An address change to report.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Address {
    pub(super) document: DocumentId,
    pub(super) url: String,
}

impl DocumentFavicons {
    fn retire(&mut self, generation: u64) {
        self.retired = self.retired.max(generation);
        let retired = self.retired;
        self.waiting
            .take_if(|waiting| waiting.generation() <= retired);
        self.address
            .take_if(|(generation, _)| *generation <= retired);
    }

    fn live_latest(&self, nonce: &str) -> Option<&Latest> {
        self.latest
            .as_ref()
            .filter(|latest| latest.nonce == nonce && !latest.released)
    }

    /// Poisons every unpaired commit and retires its generation.
    fn poison_commits(&mut self) {
        let mut newest = 0;
        for commit in &mut self.commits {
            commit.poisoned = true;
            newest = newest.max(commit.generation);
        }
        self.retire(newest);
    }

    fn poison_bindings(&mut self) {
        for binding in &mut self.bindings {
            binding.poisoned = true;
        }
    }

    /// A binding with no commit to pair with waits for the next one.
    fn wait_for_commit(&mut self, nonce: Option<String>, url: &str) {
        let poisoned = nonce.is_none();
        self.bindings.push_back(Binding {
            nonce,
            url: url.to_owned(),
            poisoned,
        });
        if self.bindings.len() > 1 {
            self.poison_bindings();
        }
        if self.bindings.len() > MAX_UNPAIRED {
            self.bindings.pop_front();
        }
    }

    /// A new main-frame document committed: generation `generation` at `url`.
    pub(super) fn commit(&mut self, generation: u64, url: &str) {
        self.retire(self.view_generation);
        self.view_generation = generation;
        let Some(binding) = self.bindings.pop_front() else {
            self.commits.push_back(Commit {
                generation,
                url: url.to_owned(),
                poisoned: false,
            });
            if self.commits.len() > 1 {
                self.poison_commits();
            }
            if self.commits.len() > MAX_UNPAIRED {
                self.commits.pop_front();
            }
            return;
        };
        let correlated = !binding.poisoned
            && binding.url == url
            && generation > self.retired
            && binding
                .nonce
                .as_deref()
                .is_some_and(|nonce| self.live_latest(nonce).is_some());
        match self.latest.as_mut().filter(|_| correlated) {
            Some(latest) => latest.generation = Some(generation),
            None => self.retire(generation),
        }
    }

    /// The renderer bound a new main-frame document as `nonce` at `url`.
    pub(super) fn bound(&mut self, nonce: &str, url: &str) {
        let prior = self.latest.take();
        let prior_correlated = prior.as_ref().and_then(|prior| prior.generation);
        if let Some(generation) = prior_correlated {
            self.retire(generation);
        }
        if self.locked.take().is_some() {
            // A new document ends the lock; nothing of the locked one is replayed (its icons
            // were dropped, and its generation is retired above).
            if prior_correlated.is_none() {
                // The locked document's own commit may still be waiting: none is trusted.
                self.poison_commits();
                self.poison_bindings();
            }
        }
        self.latest = Some(Latest {
            nonce: nonce.to_owned(),
            url: url.to_owned(),
            generation: None,
            released: false,
            document: None,
        });
        let Some(commit) = self.commits.pop_front() else {
            self.waiting = None;
            self.wait_for_commit(Some(nonce.to_owned()), url);
            return;
        };
        if commit.poisoned || commit.url != url || commit.generation <= self.retired {
            self.retire(commit.generation);
            self.waiting = None;
            return;
        }
        if let Some(latest) = self.latest.as_mut() {
            latest.generation = Some(commit.generation);
        }
        // An icon that arrived before its binding now has its document.
        self.waiting = match self.waiting.take() {
            Some(Waiting::PreCommit {
                generation,
                url: icon_url,
                png,
            }) if generation == commit.generation && icon_url == url => Some(Waiting::Bound {
                nonce: nonce.to_owned(),
                generation,
                url: icon_url,
                png,
            }),
            _ => None,
        };
    }

    /// A new main-frame document committed but could not be bound.
    pub(super) fn bind_failed(&mut self, url: &str) {
        if let Some(generation) = self.latest.take().and_then(|latest| latest.generation) {
            self.retire(generation);
        }
        self.waiting = None;
        match self.commits.pop_front() {
            Some(commit) => self.retire(commit.generation),
            None => self.wait_for_commit(None, url),
        }
    }

    /// The renderer released the context bound as `nonce`.
    pub(super) fn released(&mut self, nonce: &str) {
        if let Some(latest) = self.latest.as_mut().filter(|latest| latest.nonce == nonce) {
            latest.released = true;
            if let Some(generation) = latest.generation {
                self.retire(generation);
            }
        }
        for binding in &mut self.bindings {
            if binding.nonce.as_deref() == Some(nonce) {
                binding.poisoned = true;
            }
        }
        self.waiting
            .take_if(|waiting| matches!(waiting, Waiting::Bound { nonce: n, .. } if n == nonce));
    }

    /// The renderer died: no binding of it is live, and its unpaired ones never pair.
    pub(super) fn renderer_gone(&mut self) {
        if let Some(latest) = self.latest.as_mut() {
            latest.released = true;
        }
        self.poison_commits();
        self.poison_bindings();
        self.retire(self.view_generation);
    }

    /// The registry named the binding `nonce` as `document`. Returns the icon that waited for it.
    pub(super) fn named(&mut self, nonce: &str, document: DocumentId) -> Option<Reported> {
        if let Some(latest) = self.latest.as_mut().filter(|latest| latest.nonce == nonce) {
            latest.document = Some(document);
        }
        let retired = self.retired;
        let locked = self.locked.is_some();
        match self
            .waiting
            .take_if(|waiting| matches!(waiting, Waiting::Bound { nonce: n, .. } if n == nonce))
        {
            Some(Waiting::Bound {
                generation,
                url,
                png,
                ..
            }) if !locked && generation > retired => Some(Reported { document, url, png }),
            _ => None,
        }
    }

    /// The address change that waited for the binding `nonce` the registry just named
    /// ([`Self::named`] first).
    pub(super) fn named_address(&mut self, nonce: &str) -> Option<Address> {
        let latest = self
            .latest
            .as_ref()
            .filter(|latest| latest.nonce == nonce && !latest.released)?;
        let (document, generation) = (latest.document?, latest.generation?);
        let retired = self.retired;
        let locked = self.locked.is_some();
        match self.address.take() {
            Some((waiting, url)) if !locked && waiting == generation && waiting > retired => {
                Some(Address { document, url })
            }
            other => {
                // Another document's change keeps waiting for its own name.
                self.address = other.filter(|(waiting, _)| *waiting > generation);
                None
            }
        }
    }

    /// The main frame showed `url` while the document committed as `generation` was current.
    pub(super) fn address(&mut self, generation: u64, url: String) -> Option<Address> {
        if self.locked.is_some() || generation <= self.retired || generation != self.view_generation
        {
            return None;
        }
        if let Some(latest) = self
            .latest
            .as_ref()
            .filter(|latest| !latest.released && latest.generation == Some(generation))
        {
            return match latest.document {
                Some(document) => Some(Address { document, url }),
                None => {
                    self.address = Some((generation, url));
                    None
                }
            };
        }
        // Its commit waits for its binding: so does the change.
        if self
            .commits
            .back()
            .is_some_and(|commit| !commit.poisoned && commit.generation == generation)
        {
            self.address = Some((generation, url));
        }
        None
    }

    /// The view fetched the icon the document committed as `generation` at `url` declared.
    pub(super) fn favicon(
        &mut self,
        generation: u64,
        url: String,
        png: FaviconPng,
    ) -> Option<Reported> {
        if generation <= self.retired || generation != self.view_generation {
            return None;
        }
        if let Some(locked) = self.locked {
            // Only a document committed after the locked one, waiting for the binding that ends
            // the lock.
            if !locked.is_some_and(|locked| generation > locked) {
                return None;
            }
        } else if let Some(latest) = self.latest.as_ref().filter(|latest| {
            !latest.released && latest.generation == Some(generation) && latest.url == url
        }) {
            match latest.document {
                Some(document) => return Some(Reported { document, url, png }),
                None => {
                    self.waiting = Some(Waiting::Bound {
                        nonce: latest.nonce.clone(),
                        generation,
                        url,
                        png,
                    });
                    return None;
                }
            }
        }
        if self.commits.back().is_some_and(|commit| {
            !commit.poisoned && commit.generation == generation && commit.url == url
        }) {
            self.waiting = Some(Waiting::PreCommit {
                generation,
                url,
                png,
            });
        }
        None
    }

    /// The document is being credential-locked: no icon is reported from now on.
    pub(super) fn lock(&mut self) {
        let generation = self
            .latest
            .as_ref()
            .filter(|latest| !latest.released)
            .and_then(|latest| latest.generation);
        self.locked = Some(generation);
        self.waiting = None;
        self.address = None;
    }

    /// The lock ended early on the same document: icons that arrive from now on are reported
    /// again; none from before is replayed.
    /// Also called after a new document's binding already ended the lock: that document's icon
    /// keeps waiting.
    pub(super) fn unlock(&mut self) {
        if self.locked.take().is_some() {
            self.waiting = None;
            self.address = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "https://a.test/";
    const B: &str = "https://b.test/";

    /// The backend's side of the registry: names every binding as it is reported.
    #[derive(Default)]
    struct Page {
        favicons: DocumentFavicons,
        names: Vec<(String, DocumentId)>,
        reported: Vec<(DocumentId, String, usize)>,
        addresses: Vec<(DocumentId, String)>,
    }

    impl Page {
        fn document(&self, nonce: &str) -> DocumentId {
            self.names
                .iter()
                .find(|(n, _)| n == nonce)
                .map(|(_, d)| *d)
                .expect("named")
        }

        fn report(&mut self, reported: Option<Reported>) {
            if let Some(Reported { document, url, png }) = reported {
                self.reported.push((document, url, png.as_bytes().len()));
            }
        }

        fn navigation(&mut self, generation: u64, url: &str) -> &mut Self {
            self.favicons.commit(generation, url);
            self
        }

        /// `Bound`, then the registry names it.
        fn bound(&mut self, nonce: &str, url: &str) -> &mut Self {
            self.bound_unnamed(nonce, url);
            self.name(nonce)
        }

        fn bound_unnamed(&mut self, nonce: &str, url: &str) -> &mut Self {
            self.favicons.bound(nonce, url);
            self
        }

        fn name(&mut self, nonce: &str) -> &mut Self {
            let document = DocumentId(self.names.len() as u64 + 100);
            self.names.push((nonce.to_owned(), document));
            let reported = self.favicons.named(nonce, document);
            self.report(reported);
            let address = self.favicons.named_address(nonce);
            self.report_address(address);
            self
        }

        fn report_address(&mut self, address: Option<Address>) {
            if let Some(Address { document, url }) = address {
                self.addresses.push((document, url));
            }
        }

        /// The main frame showed `url` while `generation` was the committed document.
        fn address(&mut self, generation: u64, url: &str) -> &mut Self {
            let address = self.favicons.address(generation, url.to_owned());
            self.report_address(address);
            self
        }

        fn take_addresses(&mut self) -> Vec<(DocumentId, String)> {
            std::mem::take(&mut self.addresses)
        }

        fn bind_failed(&mut self, url: &str) -> &mut Self {
            self.favicons.bind_failed(url);
            self
        }

        fn released(&mut self, nonce: &str) -> &mut Self {
            self.favicons.released(nonce);
            self
        }

        /// An icon of `len` bytes.
        fn favicon(&mut self, generation: u64, url: &str, len: usize) -> &mut Self {
            let png = FaviconPng::new(vec![0x89; len]).expect("png");
            let reported = self.favicons.favicon(generation, url.to_owned(), png);
            self.report(reported);
            self
        }

        fn lock(&mut self) -> &mut Self {
            self.favicons.lock();
            self
        }

        fn unlock(&mut self) -> &mut Self {
            self.favicons.unlock();
            self
        }

        fn take(&mut self) -> Vec<(DocumentId, String, usize)> {
            std::mem::take(&mut self.reported)
        }
    }

    #[test]
    fn an_icon_reaches_its_document_whichever_stream_arrives_first() {
        // The live order: commit, icon, then the binding.
        let mut page = Page::default();
        page.navigation(1, A).favicon(1, A, 4).bound(A_D1, A);
        assert_eq!(page.take(), [(page.document(A_D1), A.to_owned(), 4)]);

        // The binding before its commit.
        let mut page = Page::default();
        page.bound(A_D1, A).navigation(1, A).favicon(1, A, 5);
        assert_eq!(page.take(), [(page.document(A_D1), A.to_owned(), 5)]);

        // Commit and binding before the icon, the registry naming it only afterwards.
        let mut page = Page::default();
        page.navigation(1, A)
            .bound_unnamed(A_D1, A)
            .favicon(1, A, 6);
        assert!(page.take().is_empty(), "waits for its name");
        page.name(A_D1);
        assert_eq!(page.take(), [(page.document(A_D1), A.to_owned(), 6)]);
    }

    const A_D1: &str = "d1";
    const A_D2: &str = "d2";
    const A_D3: &str = "d3";

    #[test]
    fn a_same_url_reload_after_a_lock_gets_only_its_own_icon() {
        let mut page = Page::default();
        page.navigation(1, A)
            .bound(A_D1, A)
            .lock()
            .navigation(2, A)
            .bound(A_D2, A)
            .favicon(1, A, 4)
            .favicon(2, A, 5);
        assert_eq!(
            page.take(),
            [(page.document(A_D2), A.to_owned(), 5)],
            "the locked document's late icon is dropped, the reload's own reaches it"
        );

        // Its icon before its binding.
        let mut page = Page::default();
        page.navigation(1, A)
            .bound(A_D1, A)
            .lock()
            .navigation(2, A)
            .favicon(2, A, 5)
            .favicon(1, A, 4)
            .bound(A_D2, A);
        assert_eq!(page.take(), [(page.document(A_D2), A.to_owned(), 5)]);
    }

    #[test]
    fn a_binding_of_another_url_fails_closed() {
        let mut page = Page::default();
        page.navigation(1, A)
            .favicon(1, A, 4)
            .bound("b", B)
            .bound(A_D1, A)
            .favicon(1, A, 4);
        assert!(page.take().is_empty());
    }

    #[test]
    fn overlapping_commits_fail_closed_and_the_next_document_correlates_again() {
        let mut page = Page::default();
        page.navigation(1, A)
            .navigation(2, A)
            .bound(A_D1, A)
            .favicon(2, A, 4)
            .bound(A_D2, A)
            .favicon(2, A, 4);
        assert!(page.take().is_empty());
        page.navigation(3, A).favicon(3, A, 7).bound(A_D3, A);
        assert_eq!(
            page.take(),
            [(page.document(A_D3), A.to_owned(), 7)],
            "both streams caught up: certain again"
        );
    }

    #[test]
    fn an_unresolved_locked_document_poisons_what_waits() {
        let mut page = Page::default();
        page.navigation(1, A)
            .navigation(2, A)
            .bound(A_D2, A)
            .lock()
            .favicon(2, A, 4)
            .bound(A_D3, A)
            .navigation(3, A)
            .favicon(3, A, 4);
        assert!(
            page.take().is_empty(),
            "nothing reaches D2 or D3: neither was certainly paired"
        );

        // A bind failure takes its commit's place.
        let mut page = Page::default();
        page.navigation(1, A)
            .bind_failed(A)
            .favicon(1, A, 4)
            .navigation(2, A)
            .bound(A_D2, A)
            .lock()
            .favicon(2, A, 4)
            .bound(A_D3, A)
            .favicon(2, A, 4);
        assert!(page.take().is_empty());
        page.navigation(3, A).favicon(3, A, 9);
        assert_eq!(page.take(), [(page.document(A_D3), A.to_owned(), 9)]);
    }

    #[test]
    fn bindings_that_cannot_be_told_apart_fail_closed() {
        // Locked, then another binding before either commit.
        let mut page = Page::default();
        page.bound(A_D1, A)
            .lock()
            .bound(A_D2, A)
            .navigation(1, A)
            .favicon(1, A, 4);
        assert!(page.take().is_empty());

        // Released before its commit.
        let mut page = Page::default();
        page.bound(A_D1, A)
            .released(A_D1)
            .navigation(1, A)
            .favicon(1, A, 4)
            .bound(A_D2, A)
            .favicon(1, A, 4);
        assert!(page.take().is_empty());

        // Two bindings waiting at once.
        let mut page = Page::default();
        page.bound(A_D1, A)
            .bound(A_D2, A)
            .navigation(1, A)
            .favicon(1, A, 4);
        assert!(page.take().is_empty());

        // A release of an unknown binding, then an icon of no commit.
        let mut page = Page::default();
        page.released(A_D1)
            .bound(A_D2, A)
            .favicon(1, A, 4)
            .navigation(2, A);
        assert!(page.take().is_empty());
        page.favicon(2, A, 3);
        assert_eq!(page.take(), [(page.document(A_D2), A.to_owned(), 3)]);
    }

    #[test]
    fn an_early_unlock_replays_nothing() {
        let mut page = Page::default();
        // An icon waiting for its binding when the lock begins.
        page.navigation(1, A)
            .favicon(1, A, 4)
            .lock()
            .bound_unnamed(A_D1, A);
        page.name(A_D1);
        assert!(
            page.take().is_empty(),
            "the icon waiting when the lock began"
        );

        let mut page = Page::default();
        page.navigation(1, A)
            .bound_unnamed(A_D1, A)
            .favicon(1, A, 4)
            .lock()
            .name(A_D1)
            .favicon(1, A, 5)
            .unlock();
        assert!(
            page.take().is_empty(),
            "neither the waiting icon nor one from during the lock"
        );
        page.favicon(1, A, 6);
        assert_eq!(
            page.take(),
            [(page.document(A_D1), A.to_owned(), 6)],
            "a fresh icon after the unlock"
        );
        // The registry ends the lock again once the next document commits, after its binding.
        page.lock()
            .navigation(2, A)
            .favicon(2, A, 7)
            .bound_unnamed(A_D2, A)
            .unlock()
            .name(A_D2);
        assert_eq!(page.take(), [(page.document(A_D2), A.to_owned(), 7)]);
    }

    #[test]
    fn icons_of_other_documents_are_dropped() {
        let mut page = Page::default();
        page.navigation(1, A).bound(A_D1, A);
        page.favicon(1, B, 4).favicon(2, A, 4).favicon(0, A, 4);
        assert!(page.take().is_empty(), "another URL or generation");
        page.released(A_D1).favicon(1, A, 4);
        assert!(page.take().is_empty(), "a released document");
    }

    const A_TASKS: &str = "https://a.test/#/tasks";

    #[test]
    fn a_route_reaches_its_document_whichever_stream_arrives_first() {
        // Commit, route, binding, then the registry's name.
        let mut page = Page::default();
        page.navigation(1, A)
            .address(1, A_TASKS)
            .bound_unnamed(A_D1, A);
        assert!(page.take_addresses().is_empty(), "waits for its name");
        page.name(A_D1);
        assert_eq!(
            page.take_addresses(),
            [(page.document(A_D1), A_TASKS.to_owned())]
        );

        // The binding before its commit, the route after both.
        let mut page = Page::default();
        page.bound(A_D1, A).navigation(1, A).address(1, A_TASKS);
        assert_eq!(
            page.take_addresses(),
            [(page.document(A_D1), A_TASKS.to_owned())]
        );

        // Bound and named, then routes: each one, the newest last.
        let mut page = Page::default();
        page.navigation(1, A)
            .bound(A_D1, A)
            .address(1, A_TASKS)
            .address(1, "https://a.test/#/instances");
        assert_eq!(
            page.take_addresses(),
            [
                (page.document(A_D1), A_TASKS.to_owned()),
                (page.document(A_D1), "https://a.test/#/instances".to_owned())
            ]
        );

        // Two routes before the name: only the newest waits.
        let mut page = Page::default();
        page.navigation(1, A)
            .bound_unnamed(A_D1, A)
            .address(1, "https://a.test/#/a")
            .address(1, A_TASKS)
            .name(A_D1);
        assert_eq!(
            page.take_addresses(),
            [(page.document(A_D1), A_TASKS.to_owned())]
        );
    }

    #[test]
    fn routes_of_other_or_uncertain_documents_are_dropped() {
        // A cross-document load's address, shown before its commit, names the old document;
        // once the new one commits, the old generation is retired.
        let mut page = Page::default();
        page.navigation(1, A).bound(A_D1, A).navigation(2, B);
        page.address(1, A_TASKS);
        assert!(page.take_addresses().is_empty(), "retired");
        page.bound(A_D2, B).address(2, "https://b.test/#/x");
        assert_eq!(
            page.take_addresses(),
            [(page.document(A_D2), "https://b.test/#/x".to_owned())]
        );

        // A waiting route of a document that never correlates.
        let mut page = Page::default();
        page.navigation(1, A).address(1, A_TASKS).bound("b", B);
        assert!(page.take_addresses().is_empty(), "another URL bound");

        // Overlapping commits.
        let mut page = Page::default();
        page.navigation(1, A)
            .navigation(2, A)
            .address(2, A_TASKS)
            .bound(A_D1, A)
            .bound(A_D2, A)
            .address(2, A_TASKS);
        assert!(page.take_addresses().is_empty(), "uncertain");

        // A released document, and an unknown generation.
        let mut page = Page::default();
        page.navigation(1, A).bound(A_D1, A).address(0, A_TASKS);
        page.address(2, A_TASKS).released(A_D1).address(1, A_TASKS);
        assert!(page.take_addresses().is_empty());
    }

    #[test]
    fn no_route_is_reported_while_credential_locked() {
        let mut page = Page::default();
        // One waiting when the lock begins is dropped.
        page.navigation(1, A)
            .bound_unnamed(A_D1, A)
            .address(1, A_TASKS)
            .lock()
            .name(A_D1);
        page.address(1, "https://a.test/#/locked");
        assert!(page.take_addresses().is_empty(), "locked");
        // Unlocked: later routes only, nothing replayed.
        page.unlock();
        assert!(page.take_addresses().is_empty(), "nothing replayed");
        page.address(1, A_TASKS);
        assert_eq!(
            page.take_addresses(),
            [(page.document(A_D1), A_TASKS.to_owned())]
        );
        // The next document's binding ends a lock: its own routes flow again.
        page.lock()
            .navigation(2, A)
            .address(2, "https://a.test/#/early")
            .bound(A_D2, A)
            .address(1, "https://a.test/#/stale")
            .address(2, A_TASKS);
        assert_eq!(
            page.take_addresses(),
            [(page.document(A_D2), A_TASKS.to_owned())]
        );
    }
}
