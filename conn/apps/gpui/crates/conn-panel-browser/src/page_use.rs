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
    /// An earlier Conn left the page and did not say whether text went into it. Until the page says so
    /// itself, it counts as holding some, and is sent nowhere.
    unknown: bool,
    /// Another Mac moved the tab on while this page had typed text, so the page stayed.
    left_behind: bool,
    /// The user went on using the page that stayed behind.
    carried_on: bool,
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
    /// document: more typing in it does not move the tab back. Whether this is the page's first use.
    pub(crate) fn touch(&mut self) -> bool {
        let first = !self.used && !self.left_behind;
        self.used = !self.left_behind;
        self.carried_on = self.left_behind;
        first
    }

    /// The user typed into the page. Whether this is the page's first use.
    pub(crate) fn type_text(&mut self) -> bool {
        self.typed = true;
        self.touch()
    }

    /// The page is one an earlier Conn left, which saw text typed into it.
    pub(crate) fn typed_before(&mut self) {
        self.typed = true;
    }

    /// The page is one an earlier Conn left, which said nothing of text in it.
    pub(crate) fn typing_unknown(&mut self) {
        self.unknown = true;
    }

    /// Whether only the page itself can tell if it holds text.
    #[must_use]
    pub(crate) fn is_unknown(self) -> bool {
        self.unknown
    }

    /// The page said whether it holds text. What was typed here meanwhile counts all the same.
    pub(crate) fn settle(&mut self, holds_text: bool) {
        self.unknown = false;
        self.typed |= holds_text;
    }

    /// The page shows the address another Mac moved the tab to.
    pub(crate) fn follow(&mut self) {
        self.used = false;
        self.left_behind = false;
        self.carried_on = false;
    }

    /// The page keeps its typed text and does not go where another Mac moved the tab.
    pub(crate) fn stay_behind(&mut self) {
        self.used = false;
        self.left_behind = true;
        self.carried_on = false;
    }

    /// A new document started, so the typed text is gone. Going on from a page left behind is a
    /// move made here when the user did it. Whether the page went by itself, and should now follow
    /// its tab.
    pub(crate) fn document_started(&mut self) -> bool {
        let by_itself = self.left_behind && !self.carried_on;
        self.used |= self.carried_on;
        self.left_behind = false;
        self.carried_on = false;
        self.typed = false;
        self.unknown = false;
        by_itself
    }

    /// Whether the page's address is one this Mac chose.
    #[must_use]
    pub(crate) fn is_used(self) -> bool {
        self.used
    }

    /// Whether another Mac moved the tab on and this page stayed for its typed text.
    #[must_use]
    pub(crate) fn is_left_behind(self) -> bool {
        self.left_behind
    }

    /// Whether closing the page or loading another address in it could lose typed text.
    #[must_use]
    pub(crate) fn is_unsaved(self) -> bool {
        self.typed || self.unknown
    }
}

/// What a browser tab's page shows, for the tabs shared with other Macs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageNote {
    /// The page's address, or the one it was asked to load.
    pub url: String,
    /// The page's title, else its host.
    pub title: String,
    /// How many addresses the user or an agent asked this tab for. Asking for the one it shows
    /// already is a move too.
    pub asked: u32,
    /// The user or an agent here used the page. One that only followed another Mac, or came back
    /// after a restart, has nothing to say about where it is.
    pub used: bool,
}

/// Whether two addresses are the same one, however each is written.
pub(crate) fn same_address(a: &str, b: &str) -> bool {
    a == b || matches!((url::Url::parse(a), url::Url::parse(b)), (Ok(a), Ok(b)) if a == b)
}
