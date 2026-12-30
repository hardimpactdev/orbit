//! The search over the device list: which of its rows a query leaves.

/// What the list is searched for. Without words it finds everything.
#[derive(Debug, Default)]
pub(super) struct Search {
    words: Vec<String>,
}

impl Search {
    pub(super) fn new(query: &str) -> Self {
        Self {
            words: query.split_whitespace().map(str::to_lowercase).collect(),
        }
    }

    pub(super) const fn is_on(&self) -> bool {
        !self.words.is_empty()
    }

    /// Whether every word, in any case and order, is in what a row says about itself: its name, kind, state and Mac.
    pub(super) fn finds(&self, said: &[&str]) -> bool {
        let text = said.join(" ").to_lowercase();
        self.words.iter().all(|word| text.contains(word))
    }
}

#[cfg(test)]
mod tests {
    use super::Search;

    #[test]
    fn devices_search_wants_every_word_in_any_case_and_order() {
        let row = ["iPhone 16 Pro", "iOS simulator", "Running", "node-2"];
        for query in ["", "  ", "IPHONE", "node-2 running", "simulator 16"] {
            assert!(Search::new(query).finds(&row), "{query}");
        }
        for query in ["ipad", "iphone stopped", "node-3"] {
            assert!(!Search::new(query).finds(&row), "{query}");
        }
        assert!(!Search::new(" \t").is_on() && Search::new("a").is_on());
    }
}
