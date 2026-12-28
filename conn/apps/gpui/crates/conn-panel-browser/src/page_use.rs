//! Whose move a page's address is. A tab shared between Macs follows the Mac that moved it: a page
//! that only followed, or came back after a restart, must not report its own redirects, sign-in
//! screens or late callbacks as a move made here.

/// What was done with one page on this Mac.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PageUse {
    /// The user or an agent here opened or used the page since it last followed another Mac.
    used: bool,
    /// Text went into the page since its document started: a form that may not be sent yet.
    typed: bool,
    /// Another Mac moved the tab on while this page had typed text, so the page stayed.
    left_behind: bool,
}

impl PageUse {
    /// The user or an agent here asked for the page's address.
    #[must_use]
    pub(crate) fn opened_here() -> Self {
        Self {
            used: true,
            ..Self::default()
        }
    }

    /// The user or an agent here used the page. One left behind stays that way until its next
    /// document: more typing in it does not move the tab back.
    pub(crate) fn touch(&mut self) {
        self.used = !self.left_behind;
    }

    /// The user typed into the page.
    pub(crate) fn type_text(&mut self) {
        self.touch();
        self.typed = true;
    }

    /// The page shows the address another Mac moved the tab to.
    pub(crate) fn follow(&mut self) {
        self.used = false;
        self.left_behind = false;
    }

    /// The page keeps its typed text and does not go where another Mac moved the tab.
    pub(crate) fn stay_behind(&mut self) {
        self.used = false;
        self.left_behind = true;
    }

    /// A new document started. Going on from a page left behind is a move made here.
    pub(crate) fn document_started(&mut self) {
        self.used |= self.left_behind;
        self.left_behind = false;
        self.typed = false;
    }

    /// Whether the page's address is one this Mac chose.
    #[must_use]
    pub(crate) fn is_used(self) -> bool {
        self.used
    }

    /// Whether closing the page or loading another address in it could lose typed text.
    #[must_use]
    pub(crate) fn is_unsaved(self) -> bool {
        self.typed
    }
}

/// Whether two addresses are the same one, however each is written.
pub(crate) fn same_address(a: &str, b: &str) -> bool {
    a == b || matches!((url::Url::parse(a), url::Url::parse(b)), (Ok(a), Ok(b)) if a == b)
}
