//! Links in chat text: finding them, and the title a chip shows for a thread.
//!
//! A thread link is `conn://thread/<environmentId>/<threadId>` (also `conn-dev://`, `orbit://`
//! and `orbit-dev://`, the older form). The
//! parser and the prefix matcher live in `conn_desktop::control`, one place for every scheme;
//! this module adds what chat needs on top: bare links in prose (web addresses too), the thread
//! directory chips look titles up in, and the chip label.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::ops::Range;

pub use conn_desktop::control::{ThreadLink, copied_thread_link, parse_thread_link};

/// How much of a thread id the fallback label shows.
const SHORT_ID_CHARS: usize = 8;

/// The text of a chip whose thread has no title: `Thread 1a2b3c4d`.
#[must_use]
pub fn short_label(link: &ThreadLink) -> String {
    let short: String = link.thread_id.chars().take(SHORT_ID_CHARS).collect();
    format!("Thread {short}")
}

/// Every thread chat knows, for chip titles: the primary server's and the linked environments'.
#[derive(Clone, Debug, Default)]
pub struct ThreadDirectory {
    by_thread_id: HashMap<String, Vec<DirectoryEntry>>,
    /// The ids the primary server goes by (its own environment id, its Orbit id).
    primary: Vec<String>,
}

#[derive(Clone, Debug)]
struct DirectoryEntry {
    /// The linked environment the thread lives on; `None` is the primary server.
    environment: Option<String>,
    title: String,
}

/// A thread a link points at, as the directory knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedThread {
    pub thread_id: String,
    /// The linked environment it lives on; `None` is the primary server.
    pub environment: Option<String>,
    pub title: String,
}

/// A fingerprint of the threads a directory is built from, to rebuild it only when they change.
/// The rows' order does not count: the list reorders on activity, the directory does not.
#[must_use]
pub fn fingerprint<'a>(
    primary: &[String],
    threads: impl IntoIterator<Item = (&'a str, Option<&'a str>, &'a str)>,
) -> u64 {
    let mut rows: u64 = 0;
    let mut count: u64 = 0;
    for (id, environment, title) in threads {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        (id, environment, title).hash(&mut hasher);
        rows = rows.wrapping_add(hasher.finish());
        count += 1;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (primary, rows, count).hash(&mut hasher);
    hasher.finish()
}

/// Collapses any whitespace run (including `\n` and `\r\n`) into a single space and trims ends,
/// so resolved thread titles and chip labels are always single-line.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl ThreadDirectory {
    /// The directory of `threads` as `(id, linked environment, title)`.
    pub fn new<'a>(
        primary: Vec<String>,
        threads: impl IntoIterator<Item = (&'a str, Option<&'a str>, &'a str)>,
    ) -> Self {
        let mut by_thread_id: HashMap<String, Vec<DirectoryEntry>> = HashMap::new();
        for (id, environment, title) in threads {
            by_thread_id
                .entry(id.to_owned())
                .or_default()
                .push(DirectoryEntry {
                    environment: environment.map(str::to_owned),
                    title: collapse_whitespace(title),
                });
        }
        Self {
            by_thread_id,
            primary,
        }
    }

    /// The thread `link` names. A thread on the link's own environment wins. Else a thread id
    /// held once anywhere stands in, since ids are unique and a link may carry the id the server
    /// went by before it was linked (and a `v1` link names no environment at all).
    #[must_use]
    pub fn resolve(&self, link: &ThreadLink) -> Option<ResolvedThread> {
        let entries = self.by_thread_id.get(&link.thread_id)?;
        let on_environment = link.environment_id.as_deref().and_then(|wanted| {
            entries.iter().find(|entry| match &entry.environment {
                Some(environment) => environment == wanted,
                None => self.primary.iter().any(|id| id == wanted),
            })
        });
        let only = match entries.as_slice() {
            [only] => Some(only),
            _ => None,
        };
        let entry = on_environment.or(only)?;
        Some(ResolvedThread {
            thread_id: link.thread_id.clone(),
            environment: entry.environment.clone(),
            title: entry.title.clone(),
        })
    }
}

/// What a chip says for `link`: the thread's current title; else the link's own text when it has
/// one (`[Title](conn://thread/…)`, which is not the link spelled out); else `Thread <short id>`.
#[must_use]
pub fn chip_label(
    directory: Option<&ThreadDirectory>,
    link: &ThreadLink,
    written: Option<&str>,
) -> String {
    let title = directory
        .and_then(|directory| directory.resolve(link))
        .map(|thread| collapse_whitespace(&thread.title))
        .filter(|title| !title.is_empty());
    if let Some(title) = title {
        return title;
    }
    let written = written
        .map(collapse_whitespace)
        .filter(|text| !text.is_empty() && parse_thread_link(text).is_none());
    written.unwrap_or_else(|| short_label(link))
}

/// A run of prose: plain text, or a link written out in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProsePart {
    Text(String),
    ThreadLink(String),
    /// An Orbit document link written out in prose (`orbit://document/orbit/341`): clicking opens
    /// the document in the Files panel.
    DocumentLink(String),
    /// An `http://` or `https://` address written out in prose ([`find_web_link`]).
    WebLink(String),
}

/// Splits `text` around the links written out in it: a web address ([`find_web_link`]), an Orbit
/// document link, or a thread link (a bare `conn://thread/e/t`, also `conn-dev://`, `orbit://`
/// and `orbit-dev://`, in any case). A link ends where whitespace or a bracket does; a sentence's
/// closing punctuation stays out of it. A link inside a longer one is part of that one. Text with
/// no link comes back as one part.
///
/// A thread part is any link that names a thread and its environment: a thread link, or a deep link the
/// app opens as one (`conn://thread/team/task?environmentId=env`), which a click hands to the
/// app rather than the system. A bare `conn://thread/<id>` names no environment and stays text.
#[must_use]
pub fn split_bare_links(text: &str) -> Vec<ProsePart> {
    let mut parts = Vec::new();
    let mut plain_from = 0;
    let mut at = 0;
    while at < text.len() {
        let web = find_web_link(text, at);
        let app = [
            conn_desktop::control::find_thread_link(text, at),
            next_document(text, at),
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(web) = web
            && app.is_none_or(|app| web.start < app)
        {
            if plain_from < web.start {
                parts.push(ProsePart::Text(text[plain_from..web.start].to_owned()));
            }
            parts.push(ProsePart::WebLink(text[web.clone()].to_owned()));
            plain_from = web.end;
            at = plain_from;
            continue;
        }
        let Some(start) = app else {
            break;
        };
        let after_word = text[..start]
            .chars()
            .next_back()
            .is_none_or(|before| !(before.is_alphanumeric() || matches!(before, '/' | '-' | '_')));
        let end = text[start..]
            .find(conn_desktop::control::is_thread_link_terminator)
            .map_or(text.len(), |offset| start + offset);
        let candidate = text[start..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ']']);
        let part = if !after_word {
            None
        } else if names_a_thread(candidate) {
            Some(ProsePart::ThreadLink(candidate.to_owned()))
        } else if conn_desktop::control::parse_document_link(candidate).is_some() {
            Some(ProsePart::DocumentLink(candidate.to_owned()))
        } else {
            None
        };
        if let Some(part) = part {
            if plain_from < start {
                parts.push(ProsePart::Text(text[plain_from..start].to_owned()));
            }
            parts.push(part);
            plain_from = start + candidate.len();
            at = plain_from;
        } else {
            at = start + 1;
        }
    }
    if plain_from < text.len() {
        parts.push(ProsePart::Text(text[plain_from..].to_owned()));
    }
    parts
}

/// Whether a whole link names a thread on an environment: a thread link, or a deep link that
/// opens one.
fn names_a_thread(link: &str) -> bool {
    parse_thread_link(link).is_some()
        || matches!(
            conn_desktop::control::parse_deep_link(link),
            Some(conn_desktop::control::DeepLink::Thread {
                environment_id: Some(_),
                ..
            })
        )
}

/// The byte offset of the first Orbit document link (`orbit://document/`, any case) starting at or after `from`.
fn next_document(text: &str, from: usize) -> Option<usize> {
    let lower = text.get(from..)?.to_ascii_lowercase();
    lower.find("orbit://document/").map(|offset| from + offset)
}

/// The byte range of the first web address written out in `text` at or after `from`: an explicit
/// `http://` or `https://` (any case) and a host, dotless ones such as `localhost` included.
///
/// The address ends at whitespace, a quote, an angle bracket or a closing bracket it did not
/// open, so `(https://a.test/x_(y))` gives `https://a.test/x_(y)`. A sentence's closing
/// punctuation stays out of it, and so do the marks that close emphasis opened before it
/// (`**https://a.test**`); marks of its own stay (`https://a.test/__tests__`). A scheme that only
/// ends in `http` (`git+https://`) is not one.
#[must_use]
pub fn find_web_link(text: &str, from: usize) -> Option<Range<usize>> {
    text.get(from..)?
        .match_indices("://")
        .find_map(|(offset, _)| {
            let colon = from + offset;
            let start = ["https", "http"].iter().find_map(|scheme| {
                let start = colon.checked_sub(scheme.len())?;
                (start >= from && text.get(start..colon)?.eq_ignore_ascii_case(scheme))
                    .then_some(start)
            })?;
            web_link_at(text, start)
        })
}

/// The web address of [`find_web_link`] that starts exactly at byte `start` of `text`.
pub(crate) fn web_link_at(text: &str, start: usize) -> Option<Range<usize>> {
    let rest = after_web_scheme(text.get(start..)?)?;
    // `_https://a.test_` is emphasis; `name_https://` is a word.
    let inside_word = text[..start]
        .trim_end_matches('_')
        .chars()
        .next_back()
        .is_some_and(|before| before.is_alphanumeric() || matches!(before, '/' | '-' | '+'));
    if inside_word {
        return None;
    }
    let authority = rest.find(|ch| !is_authority_char(ch)).unwrap_or(rest.len());
    let has_path = rest[authority..].starts_with(['/', '?', '#']);
    let written = if has_path {
        let end = rest
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '`' | '\u{201c}' | '\u{201d}')
            })
            .unwrap_or(rest.len());
        &rest[..end]
    } else {
        &rest[..authority]
    };
    let mut written = &written[..unopened_bracket(written).unwrap_or(written.len())];
    loop {
        written = written.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '\u{2019}']);
        match without_closing_marks(&text[..start], written) {
            Some(inner) => written = inner,
            None => break,
        }
    }
    let end = text.len() - rest.len() + written.len();
    is_whole_web_link(&text[start..end]).then_some(start..end)
}

/// Whether all of `link` is one web address, as inline code or a Markdown destination holds it:
/// `http://` or `https://` written out, a real host and no whitespace. A placeholder host
/// (`https://{host}/x`, `https://...`) is not one.
pub(crate) fn is_whole_web_link(link: &str) -> bool {
    let Some(rest) = after_web_scheme(link) else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or_default();
    host.contains(char::is_alphanumeric)
        && host.chars().all(is_authority_char)
        && !link.contains(char::is_whitespace)
        && conn_desktop::control::is_web_url(link)
}

/// What follows the `http://` or `https://` that `text` starts with, in any case.
fn after_web_scheme(text: &str) -> Option<&str> {
    ["https://", "http://"].iter().find_map(|prefix| {
        let (head, rest) = text.split_at_checked(prefix.len())?;
        head.eq_ignore_ascii_case(prefix).then_some(rest)
    })
}

/// The characters a written host, its port and its user are made of. The URL parser accepts more
/// (`localhost's`, `{host}`), which in chat is the text around an address or a placeholder.
fn is_authority_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '-' | '.' | '_' | '%' | ':' | '@' | '[' | ']')
}

/// `written` without the `*`, `_` or `~` marks at its end that close emphasis opened in `before`,
/// the text the address follows. Marks that close nothing there are part of the address, and so is
/// the end of a `__name__` that is its last segment. A single mark that starts a segment
/// (`/_search`, `/_cluster/health`) is a prefix: it does not claim the mark that closes the prose.
fn without_closing_marks<'a>(before: &str, written: &'a str) -> Option<&'a str> {
    let mark = written
        .chars()
        .next_back()
        .filter(|ch| matches!(ch, '*' | '_' | '~'))?;
    let inner = written.trim_end_matches(mark);
    let run = written.len() - inner.len();
    let segment = inner.rsplit(['/', '?', '#', '&', '=']).next()?;
    let own = open_marks(segment, mark, |_| true);
    if mark == '_' && run > 1 && own.contains(&run) {
        return None;
    }
    // A mark in a path (`src/_x`) or in an earlier address opens nothing in the prose.
    let around = open_marks(before, mark, |at| {
        let word = before[..at].rsplit(char::is_whitespace).next();
        !before[..at].ends_with('/') && word.is_none_or(|word| !word.contains("://"))
    });
    // One run may close both: `__https://a.test/__tests____`.
    let closing = around.into_iter().rev().find(|len| {
        *len == run
            || run
                .checked_sub(*len)
                .is_some_and(|rest| own.contains(&rest))
    })?;
    Some(&written[..written.len() - closing])
}

/// The lengths of the runs of `mark` in `text` that open emphasis `text` does not close, in order.
/// `may_open` is asked about the byte offset of a run that reads as an opening one.
fn open_marks(text: &str, mark: char, may_open: impl Fn(usize) -> bool) -> Vec<usize> {
    let mut open = Vec::new();
    let mut at = 0;
    while let Some(offset) = text[at..].find(mark) {
        let from = at + offset;
        let after = text[from..].trim_start_matches(mark);
        at = text.len() - after.len();
        let before = text[..from].chars().next_back();
        let next = after.chars().next();
        let opens = before.is_none_or(|ch| !ch.is_alphanumeric())
            && next.is_none_or(|ch| {
                !ch.is_whitespace()
                    && !matches!(ch, '/' | '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']')
            });
        let closes = before.is_some_and(|ch| !ch.is_whitespace())
            && (mark != '_' || next.is_none_or(|ch| !ch.is_alphanumeric()));
        if opens && may_open(from) {
            open.push(at - from);
        } else if closes && let Some(opener) = open.iter().rposition(|len| *len == at - from) {
            open.remove(opener);
        }
    }
    open
}

/// The byte offset of the first `)` or `]` in `text` that nothing in `text` opened.
fn unopened_bracket(text: &str) -> Option<usize> {
    let (mut round, mut square) = (0_usize, 0_usize);
    for (at, ch) in text.char_indices() {
        let open = match ch {
            '(' | ')' => &mut round,
            '[' | ']' => &mut square,
            _ => continue,
        };
        if matches!(ch, '(' | '[') {
            *open += 1;
        } else if *open == 0 {
            return Some(at);
        } else {
            *open -= 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(environment: Option<&str>, thread: &str) -> ThreadLink {
        ThreadLink {
            environment_id: environment.map(str::to_owned),
            thread_id: thread.to_owned(),
        }
    }

    fn directory() -> ThreadDirectory {
        ThreadDirectory::new(
            vec!["env-main".to_owned(), "orbit-main".to_owned()],
            [
                ("thr-main", None, "  Fix the build "),
                ("thr-remote", Some("env-box"), "Port the parser"),
                ("thr-untitled", None, "   "),
                ("thr-twin", None, "Twin on main"),
                ("thr-twin", Some("env-box"), "Twin on box"),
            ],
        )
    }

    #[test]
    fn splits_out_bare_document_links() {
        assert_eq!(
            split_bare_links("Also orbit://document/x/1 and ORBIT://document/orbit/2!"),
            vec![
                ProsePart::Text("Also ".to_owned()),
                ProsePart::DocumentLink("orbit://document/x/1".to_owned()),
                ProsePart::Text(" and ".to_owned()),
                ProsePart::DocumentLink("ORBIT://document/orbit/2".to_owned()),
                ProsePart::Text("!".to_owned()),
            ]
        );
        assert_eq!(
            split_bare_links("Read orbit://document/orbit/341, then (orbit://document/42/7)."),
            vec![
                ProsePart::Text("Read ".to_owned()),
                ProsePart::DocumentLink("orbit://document/orbit/341".to_owned()),
                ProsePart::Text(", then (".to_owned()),
                ProsePart::DocumentLink("orbit://document/42/7".to_owned()),
                ProsePart::Text(").".to_owned()),
            ]
        );
        for text in [
            "conn://document-start",
            "conn://annotations",
            "xorbit://document/orbit/1",
            "orbit://document/orbit/0",
            "orbit://document/orbit",
            "conn://document/orbit/341",
            "conn-dev://document/orbit/341",
            "orbit-dev://document/orbit/341",
        ] {
            assert_eq!(
                split_bare_links(text),
                vec![ProsePart::Text(text.to_owned())],
                "{text}"
            );
        }
        assert_eq!(
            split_bare_links("conn://thread/e1/t1 orbit://document/orbit/9"),
            vec![
                ProsePart::ThreadLink("conn://thread/e1/t1".to_owned()),
                ProsePart::Text(" ".to_owned()),
                ProsePart::DocumentLink("orbit://document/orbit/9".to_owned()),
            ]
        );
    }

    #[test]
    fn both_schemes_name_the_same_thread() {
        assert_eq!(
            parse_thread_link("conn://thread/env-main/thr-main"),
            parse_thread_link("orbit://thread/env-main/thr-main"),
        );
    }

    #[test]
    fn a_chip_shows_the_stores_title_not_the_written_text() {
        let label = chip_label(
            Some(&directory()),
            &link(Some("env-main"), "thr-main"),
            Some("An old title"),
        );
        assert_eq!(label, "Fix the build");
    }

    #[test]
    fn a_linked_environments_thread_resolves_on_its_environment() {
        let found = directory()
            .resolve(&link(Some("env-box"), "thr-remote"))
            .unwrap();
        assert_eq!(found.environment.as_deref(), Some("env-box"));
        assert_eq!(found.title, "Port the parser");
    }

    #[test]
    fn the_links_environment_picks_between_twin_ids() {
        let directory = directory();
        let on_box = directory
            .resolve(&link(Some("env-box"), "thr-twin"))
            .unwrap();
        let on_main = directory
            .resolve(&link(Some("orbit-main"), "thr-twin"))
            .unwrap();
        assert_eq!(on_box.title, "Twin on box");
        assert_eq!(on_main.title, "Twin on main");
        // No environment and two threads: no guess.
        assert_eq!(directory.resolve(&link(None, "thr-twin")), None);
    }

    #[test]
    fn a_thread_id_held_once_resolves_whatever_environment_the_link_names() {
        let directory = directory();
        assert!(directory.resolve(&link(None, "thr-main")).is_some());
        assert!(
            directory
                .resolve(&link(Some("env-old-name"), "thr-main"))
                .is_some()
        );
        assert_eq!(directory.resolve(&link(Some("env-main"), "thr-gone")), None);
    }

    #[test]
    fn the_label_falls_back_to_the_written_text_then_a_short_id() {
        let unknown = link(Some("env-main"), "0123456789abcdef");
        assert_eq!(
            chip_label(Some(&directory()), &unknown, Some("  Handoff \n notes ")),
            "Handoff notes"
        );
        assert_eq!(
            chip_label(Some(&directory()), &unknown, None),
            "Thread 01234567"
        );
        assert_eq!(chip_label(None, &unknown, Some("")), "Thread 01234567");
        // The link spelled out is not a title.
        assert_eq!(
            chip_label(
                None,
                &unknown,
                Some("conn://thread/env-main/0123456789abcdef")
            ),
            "Thread 01234567"
        );
        // A thread without a title falls back too.
        assert_eq!(
            chip_label(
                Some(&directory()),
                &link(None, "thr-untitled"),
                Some("Written")
            ),
            "Written"
        );
    }

    #[test]
    fn the_short_label_handles_short_and_multibyte_ids() {
        assert_eq!(short_label(&link(None, "abc")), "Thread abc");
        assert_eq!(short_label(&link(None, "éééééééééé")), "Thread éééééééé");
    }

    #[test]
    fn bare_links_split_out_of_prose() {
        assert_eq!(
            split_bare_links("See conn://thread/e1/t1, then orbit://thread/e2/t2."),
            vec![
                ProsePart::Text("See ".to_owned()),
                ProsePart::ThreadLink("conn://thread/e1/t1".to_owned()),
                ProsePart::Text(", then ".to_owned()),
                ProsePart::ThreadLink("orbit://thread/e2/t2".to_owned()),
                ProsePart::Text(".".to_owned()),
            ]
        );
    }

    #[test]
    fn bare_orbit_thread_links_split_out_of_prose_in_any_case() {
        assert_eq!(
            split_bare_links(
                "See orbit://thread/e1/t1, ORBIT-DEV://Thread/e2/t2 and CONN://thread/e3/thr3."
            ),
            vec![
                ProsePart::Text("See ".to_owned()),
                ProsePart::ThreadLink("orbit://thread/e1/t1".to_owned()),
                ProsePart::Text(", ".to_owned()),
                ProsePart::ThreadLink("ORBIT-DEV://Thread/e2/t2".to_owned()),
                ProsePart::Text(" and ".to_owned()),
                ProsePart::ThreadLink("CONN://thread/e3/thr3".to_owned()),
                ProsePart::Text(".".to_owned()),
            ]
        );
        assert_eq!(
            split_bare_links("Open (orbit-dev://thread/team/task?environmentId=env)!"),
            vec![
                ProsePart::Text("Open (".to_owned()),
                ProsePart::ThreadLink("orbit-dev://thread/team/task?environmentId=env".to_owned()),
                ProsePart::Text(")!".to_owned()),
            ]
        );
        for text in [
            "orbit://thread/only-one",
            "xorbit://thread/e1/t1",
            "orbit://task/42",
        ] {
            assert_eq!(
                split_bare_links(text),
                vec![ProsePart::Text(text.to_owned())],
                "{text}"
            );
        }
    }

    #[test]
    fn a_link_alone_is_one_part_and_prose_alone_stays_whole() {
        assert_eq!(
            split_bare_links("conn://thread/e1/t1"),
            vec![ProsePart::ThreadLink("conn://thread/e1/t1".to_owned())]
        );
        assert_eq!(
            split_bare_links("nothing to see"),
            vec![ProsePart::Text("nothing to see".to_owned())]
        );
        assert_eq!(split_bare_links(""), Vec::new());
    }

    #[test]
    fn bare_links_stop_at_brackets_and_skip_what_is_not_a_link() {
        assert_eq!(
            split_bare_links("(conn://thread/e1/t1) and conn://thread/only-one"),
            vec![
                ProsePart::Text("(".to_owned()),
                ProsePart::ThreadLink("conn://thread/e1/t1".to_owned()),
                ProsePart::Text(") and conn://thread/only-one".to_owned()),
            ]
        );
        // A link whose query names the environment is one too, up to the sentence's end.
        assert_eq!(
            split_bare_links(
                "Open conn://thread/team/task?environmentId=env. Or conn-dev://thread/e1/t1!"
            ),
            vec![
                ProsePart::Text("Open ".to_owned()),
                ProsePart::ThreadLink("conn://thread/team/task?environmentId=env".to_owned()),
                ProsePart::Text(". Or ".to_owned()),
                ProsePart::ThreadLink("conn-dev://thread/e1/t1".to_owned()),
                ProsePart::Text("!".to_owned()),
            ]
        );
        // Inside a longer URL it is not a link of its own.
        for url in [
            "https://x.test/?next=/conn://thread/e1/t1",
            "https://x.test/?next=/orbit://thread/e1/t1",
            "https://x.test/?next=conn://thread/e1/t1",
            "http://localhost:3000/?next=orbit://document/orbit/341",
        ] {
            assert_eq!(
                split_bare_links(url),
                vec![ProsePart::WebLink(url.to_owned())],
                "{url}"
            );
        }
    }

    /// The web addresses [`split_bare_links`] finds, after checking the parts still spell `text`.
    fn web_links(text: &str) -> Vec<String> {
        let mut spelled = String::new();
        let mut links = Vec::new();
        for part in split_bare_links(text) {
            match part {
                ProsePart::WebLink(url) => {
                    spelled.push_str(&url);
                    links.push(url);
                }
                ProsePart::Text(part)
                | ProsePart::ThreadLink(part)
                | ProsePart::DocumentLink(part) => spelled.push_str(&part),
            }
        }
        assert_eq!(spelled, text);
        links
    }

    #[test]
    fn bare_web_addresses_split_out_of_prose() {
        for (text, expected) in [
            ("http://localhost:3000", "http://localhost:3000"),
            ("See http://beast:8080/health.", "http://beast:8080/health"),
            ("(https://menbasic.test)", "https://menbasic.test"),
            ("[http://localhost:3000], then", "http://localhost:3000"),
            ("Is it HTTPS://Menbasic.test?!", "HTTPS://Menbasic.test"),
            ("https://menbasic.test's page", "https://menbasic.test"),
            ("`http://localhost:3000`", "http://localhost:3000"),
            ("**http://localhost:3000/a**", "http://localhost:3000/a"),
            ("**http://localhost:3000**.", "http://localhost:3000"),
            ("_http://beast/x_", "http://beast/x"),
            ("**_http://beast/x._**", "http://beast/x"),
            ("~~old: http://beast/x~~", "http://beast/x"),
            ("**see http://beast/__tests__**", "http://beast/__tests__"),
            (
                "_Check http://beast/_cluster/health._",
                "http://beast/_cluster/health",
            ),
            (
                "_Check http://beast/_cluster/health_.",
                "http://beast/_cluster/health",
            ),
            ("_Check http://beast/_search_", "http://beast/_search"),
            ("__Check http://beast/_search__", "http://beast/_search"),
            ("__Check http://beast/__a__/b__", "http://beast/__a__/b"),
            ("*Check http://beast/*x*", "http://beast/*x"),
            (
                "Check http://beast/_cluster/health_",
                "http://beast/_cluster/health_",
            ),
            (
                "__dirname is http://beast/__tests__",
                "http://beast/__tests__",
            ),
            (
                "_see http://beast/?in=__tests___",
                "http://beast/?in=__tests__",
            ),
            ("__http://beast/__tests____", "http://beast/__tests__"),
            ("_see http://beast/__tests___.", "http://beast/__tests__"),
            ("http://beast/__tests__", "http://beast/__tests__"),
            ("See http://beast/__tests__.", "http://beast/__tests__"),
            ("(http://beast/__tests__)", "http://beast/__tests__"),
            ("my_var __init__ http://beast/x__", "http://beast/x__"),
            ("**Note** http://beast/*x*, ok", "http://beast/*x*"),
            ("~/a and http://beast/x~", "http://beast/x~"),
            ("src/_a http://beast/b_", "http://beast/b_"),
            (r#"{"url":"http://beast/x"}"#, "http://beast/x"),
            ("\u{201c}http://beast/x\u{201d}", "http://beast/x"),
            ("(http://beast/a_(b)).", "http://beast/a_(b)"),
            ("http://beast/a)b", "http://beast/a"),
            ("http://[::1]:3000/x", "http://[::1]:3000/x"),
            ("http://beast/?a=1&b=[2]#c;", "http://beast/?a=1&b=[2]#c"),
            ("http://beast/Moore's_law", "http://beast/Moore's_law"),
        ] {
            assert_eq!(web_links(text), vec![expected.to_owned()], "{text}");
        }
        assert_eq!(
            web_links("http://localhost:3000,http://localhost:3001 conn://thread/e/t"),
            vec!["http://localhost:3000", "http://localhost:3001"]
        );
        assert_eq!(
            web_links("http://beast/_a http://beast/b_"),
            vec!["http://beast/_a", "http://beast/b_"]
        );
    }

    #[test]
    fn text_that_is_not_a_web_address_stays_text() {
        for text in [
            "http://",
            "http:// localhost",
            "https://...",
            "https://{host}/x",
            "http://:3000",
            "http://localhost:99999",
            "http:localhost",
            "menbasic.test",
            "localhost:3000",
            "git+https://a.test/x.git",
            "xhttps://a.test",
            "x_https://a.test",
            "javascript:alert(1)",
            "data:text/html,hi",
            "vbscript:x",
            "file:///tmp/a.md",
            "conn://app/welcome",
            "ftp://a.test",
        ] {
            assert_eq!(
                split_bare_links(text),
                vec![ProsePart::Text(text.to_owned())],
                "{text}"
            );
            assert_eq!(find_web_link(text, 0), None, "{text}");
        }
    }

    #[test]
    fn the_fingerprint_changes_with_a_title_or_the_primary_ids() {
        let primary = vec!["env-main".to_owned()];
        let a = fingerprint(&primary, [("t", None, "One")]);
        assert_eq!(a, fingerprint(&primary, [("t", None, "One")]));
        assert_ne!(a, fingerprint(&primary, [("t", None, "Two")]));
        assert_ne!(a, fingerprint(&["other".to_owned()], [("t", None, "One")]));
        assert_ne!(a, fingerprint(&primary, [("t", Some("mini"), "One")]));
        let both = fingerprint(&primary, [("t", None, "One"), ("u", None, "Two")]);
        assert_eq!(
            both,
            fingerprint(&primary, [("u", None, "Two"), ("t", None, "One")]),
            "a reorder is the same directory"
        );
        assert_ne!(both, a, "a thread more is another");
    }

    #[test]
    fn multiline_thread_titles_collapse_to_a_single_line() {
        let directory = ThreadDirectory::new(
            vec!["env-main".to_owned()],
            [
                ("thr-lf", None, "  Fix\nthe\n\nbuild  "),
                ("thr-crlf", None, "Port\r\n  the\rparser"),
                ("thr-blank", None, "\n\r\n  \t "),
            ],
        );

        let lf = directory
            .resolve(&link(Some("env-main"), "thr-lf"))
            .expect("lf thread resolves");
        assert_eq!(lf.title, "Fix the build", "LF title collapses");
        assert_eq!(
            chip_label(Some(&directory), &link(Some("env-main"), "thr-lf"), None),
            "Fix the build",
            "chip_label collapses LF in resolved thread title"
        );

        let crlf = directory
            .resolve(&link(Some("env-main"), "thr-crlf"))
            .expect("crlf thread resolves");
        assert_eq!(crlf.title, "Port the parser", "CRLF/CR title collapses");
        assert_eq!(
            chip_label(
                Some(&directory),
                &link(Some("env-main"), "thr-crlf"),
                Some("Fallback"),
            ),
            "Port the parser",
            "chip_label collapses CRLF/CR in resolved thread title"
        );

        assert_eq!(
            chip_label(
                Some(&directory),
                &link(Some("env-main"), "thr-blank"),
                Some("Written\r\nfallback"),
            ),
            "Written fallback",
            "whitespace/newline-only resolved title falls back to collapsed written text"
        );
    }
}
