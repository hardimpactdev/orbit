//! The `threadTabs` section of a Conn profile's settings: each thread's right-panel tabs, in a form
//! that is safe to share between a user's devices.
//!
//! No Hub route: it is the value of one section of `conn:profile:settings:patch`. The Hub checks a
//! write with [`ThreadTabsSection::decode`], and Conn checks what it reads with the same function
//! and builds what it sends from the same types, so the two can never disagree about what is safe.
//!
//! Every field is a type that only holds a safe value. A URL, title, path or route that could carry
//! a credential is refused whole, never trimmed to something that looks safe: the tab then keeps its
//! identity alone. No error repeats a refused value.
//!
//! - `threads` is ordered by change, most recent first, so a full section evicts from its end.
//! - A thread that is missing says nothing about its tabs, and neither does a tab that is missing
//!   from a thread. Only [`ThreadTabs::closed`] says that a tab was closed.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The section's name in the settings document.
pub const SECTION: &str = "threadTabs";
/// The section's schema. A reader that does not know the schema leaves the section alone.
pub const SCHEMA: i64 = 1;
/// The most threads a section holds.
pub const MAX_THREADS: usize = 500;
/// The most open tabs a shared thread holds.
pub const MAX_TABS: usize = 100;
/// The most closed tabs a shared thread remembers, the latest closed first.
pub const MAX_CLOSED: usize = 128;
/// The most bytes one thread takes as compact JSON.
pub const MAX_THREAD_BYTES: usize = 32 * 1024;
/// The most bytes the section takes as compact JSON.
pub const MAX_SECTION_BYTES: usize = 256 * 1024;

const MAX_ID_BYTES: usize = 100;
const MAX_ADDON_ID_BYTES: usize = 64;
const MAX_TITLE_CHARS: usize = 200;
const MAX_URL_BYTES: usize = 2048;
const MAX_PATH_BYTES: usize = 1024;

/// A string type that only holds what its check accepts. Its error names the type, not the value.
macro_rules! checked_string {
    ($(#[$doc:meta])* $name:ident, $check:expr) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            /// The value, or `None` when it is not safe to share.
            #[must_use]
            pub fn new(value: &str) -> Option<Self> {
                let check: fn(&str) -> bool = $check;
                check(value).then(|| Self(value.to_owned()))
            }

            /// The value as text.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = &'static str;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(&value).ok_or(concat!("invalid ", stringify!($name)))
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

checked_string!(
    /// A Conn environment's id, without spaces or colons, as in the profile's other sections.
    EnvironmentId,
    |v| is_owner_id(v) && !v.contains(':')
);
checked_string!(
    /// A thread's id within its environment.
    ThreadId,
    is_owner_id
);
checked_string!(
    /// A tab's stable identity within its thread, the same on every device.
    TabId,
    |v| is_name(v, MAX_ID_BYTES, "-_.:") && !labels_secret(v)
);
checked_string!(
    /// A terminal's name within its thread, such as `term-1`. It opens nothing by itself: the
    /// thread's server decides who may attach.
    TerminalId,
    |v| is_name(v, MAX_ID_BYTES, "-_.")
);
checked_string!(
    /// A tab title without control characters or anything that looks like a credential.
    Title,
    is_title
);
checked_string!(
    /// An absolute HTTP or HTTPS address without userinfo or sensitive parameters.
    WebUrl,
    is_web_url
);
checked_string!(
    /// A project-relative file path.
    ProjectPath,
    is_project_path
);
checked_string!(
    /// An add-on's own route: an absolute path with an optional ordinary query.
    PanelRoute,
    is_panel_route
);
checked_string!(
    /// An Orbit Project's slug or numeric id, as a document link names it.
    ProjectRef,
    |v| is_name(v, 63, "-_")
);
checked_string!(
    /// A forge's host in lowercase, with its port when it has one, such as `github.com`.
    ForgeHost,
    |v| v.len() <= 255 && is_authority(v) && !v.contains(|c: char| c.is_ascii_uppercase())
);
checked_string!(
    /// A repository's path on its forge: `<owner>/<name>`, or as many groups as the forge nests.
    Repository,
    is_repository
);

impl TabId {
    /// A new identity from random `bits`.
    #[must_use]
    pub fn from_random(bits: u128) -> Self {
        Self(format!("{bits:032x}"))
    }
}

impl Title {
    /// `text` as a title: one line, trimmed and cut to the longest title. `None` when nothing is
    /// left or any of it, the part cut off included, looks like a credential.
    #[must_use]
    pub fn from_text(text: &str) -> Option<Self> {
        if leaks(text) {
            return None;
        }
        let line: String = text
            .chars()
            .map(|c| if is_hidden(c) { ' ' } else { c })
            .collect();
        let cut: String = line.trim().chars().take(MAX_TITLE_CHARS).collect();
        Self::new(cut.trim_end())
    }
}

/// What a tab shows: a built-in surface or a configured add-on.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TabKind {
    /// The Files tree.
    Files,
    /// The thread's changes.
    Diff,
    /// The thread's terminals.
    Terminal,
    /// A web page.
    Browser,
    /// The database client.
    Database,
    /// Pull requests.
    PullRequests,
    /// A simulator or device.
    Device,
    /// One file or Orbit document.
    File,
    /// The add-on with this id, installed here or not.
    Addon(String),
}

const ADDON_PREFIX: &str = "addon:";

impl TabKind {
    /// The kind `name` names, in the form [`TabKind`] is written: `files`, `addon:<id>`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "files" => Self::Files,
            "diff" => Self::Diff,
            "terminal" => Self::Terminal,
            "browser" => Self::Browser,
            "database" => Self::Database,
            "pull-requests" => Self::PullRequests,
            "device" => Self::Device,
            "file" => Self::File,
            other => {
                let id = other.strip_prefix(ADDON_PREFIX)?;
                let safe = (1..=MAX_ADDON_ID_BYTES).contains(&id.len())
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
                return safe.then(|| Self::Addon(id.to_owned()));
            }
        })
    }

    /// The name [`Self::parse`] reads back.
    #[must_use]
    pub fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(match self {
            Self::Files => "files",
            Self::Diff => "diff",
            Self::Terminal => "terminal",
            Self::Browser => "browser",
            Self::Database => "database",
            Self::PullRequests => "pull-requests",
            Self::Device => "device",
            Self::File => "file",
            Self::Addon(id) => return Cow::Owned(format!("{ADDON_PREFIX}{id}")),
        })
    }
}

impl TryFrom<String> for TabKind {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value).ok_or("invalid TabKind")
    }
}

impl From<TabKind> for String {
    fn from(value: TabKind) -> Self {
        value.name().into_owned()
    }
}

/// Where a tab points. Each kind of tab takes only its own destinations ([`Destination::suits`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Destination {
    /// A browser tab's page.
    Url {
        /// The page's address.
        url: WebUrl,
    },
    /// A project file.
    File {
        /// The file.
        path: ProjectPath,
        /// The line shown, from 1.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<NonZeroU32>,
    },
    /// An Orbit Project document.
    Document {
        /// The Project.
        project: ProjectRef,
        /// The document's entry id in the Project.
        entry: NonZeroU64,
    },
    /// One pull request.
    PullRequest {
        /// The forge. Two forges can hold the same repository path and number.
        host: ForgeHost,
        /// The repository.
        repository: Repository,
        /// The pull request's number.
        number: NonZeroU64,
    },
    /// An add-on's own route.
    Route {
        /// The route.
        route: PanelRoute,
    },
    /// One of the thread's terminals, by name.
    Terminal {
        /// The terminal.
        terminal_id: TerminalId,
    },
}

impl Destination {
    /// A page, or `None` when its address is not safe to share.
    #[must_use]
    pub fn url(url: &str) -> Option<Self> {
        WebUrl::new(url).map(|url| Self::Url { url })
    }

    /// A project file and the line shown (none for 0), or `None` when its path is not safe to share.
    #[must_use]
    pub fn file(path: &str, line: Option<u32>) -> Option<Self> {
        let line = line.and_then(NonZeroU32::new);
        ProjectPath::new(path).map(|path| Self::File { path, line })
    }

    /// An Orbit document, or `None` when the reference is malformed.
    #[must_use]
    pub fn document(project: &str, entry: u64) -> Option<Self> {
        Some(Self::Document {
            project: ProjectRef::new(project)?,
            entry: NonZeroU64::new(entry)?,
        })
    }

    /// A pull request, or `None` when the reference is malformed.
    #[must_use]
    pub fn pull_request(host: &str, repository: &str, number: u64) -> Option<Self> {
        Some(Self::PullRequest {
            host: ForgeHost::new(&host.to_ascii_lowercase())?,
            repository: Repository::new(repository)?,
            number: NonZeroU64::new(number)?,
        })
    }

    /// An add-on's route, or `None` when it is not safe to share.
    #[must_use]
    pub fn route(route: &str) -> Option<Self> {
        PanelRoute::new(route).map(|route| Self::Route { route })
    }

    /// A terminal by name, or `None` when the name is malformed.
    #[must_use]
    pub fn terminal(terminal_id: &str) -> Option<Self> {
        TerminalId::new(terminal_id).map(|terminal_id| Self::Terminal { terminal_id })
    }

    /// Whether a tab of `kind` can point here.
    #[must_use]
    pub fn suits(&self, kind: &TabKind) -> bool {
        matches!(
            (self, kind),
            (Self::Url { .. }, TabKind::Browser)
                | (Self::File { .. } | Self::Document { .. }, TabKind::File)
                | (Self::PullRequest { .. }, TabKind::PullRequests)
                | (Self::Route { .. }, TabKind::Addon(_))
                | (Self::Terminal { .. }, TabKind::Terminal)
        )
    }
}

/// One shared tab.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tab {
    /// The tab's identity.
    pub id: TabId,
    /// What it shows.
    pub kind: TabKind,
    /// Its title, when it has a safe one of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<Title>,
    /// Where it points. `None` when it points nowhere or nowhere safe to share.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<Destination>,
}

/// One thread's shared tabs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ThreadTabs {
    /// The environment the thread lives on. Two environments can hold the same thread id.
    pub environment_id: EnvironmentId,
    /// The thread.
    pub thread_id: ThreadId,
    /// The open tabs, in strip order.
    pub tabs: Vec<Tab>,
    /// The selected tab, one of `tabs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<TabId>,
    /// Tabs a user or agent closed, the latest first. A device also leaves one mark of its last
    /// write here, an id no tab has (`push:<device>:<random>`), to learn after a lost answer whether
    /// the write arrived. Pass on what you do not know.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub closed: Vec<TabId>,
}

impl ThreadTabs {
    /// The thread these tabs belong to, for ordering and lookups.
    #[must_use]
    pub fn key(&self) -> (&EnvironmentId, &ThreadId) {
        (&self.environment_id, &self.thread_id)
    }

    /// The open tab with this id.
    #[must_use]
    pub fn tab(&self, id: &TabId) -> Option<&Tab> {
        self.tabs.iter().find(|tab| tab.id == *id)
    }

    /// Checks the rules that span fields: counts, distinct ids, the selection, each destination's
    /// kind, and the thread's size.
    ///
    /// # Errors
    ///
    /// The first broken rule, by its path within the thread.
    pub fn check(&self) -> Result<(), Invalid> {
        if self.tabs.len() > MAX_TABS {
            return Err(Invalid::new(".tabs", "must have at most 100 tabs"));
        }
        if self.closed.len() > MAX_CLOSED {
            return Err(Invalid::new(".closed", "must have at most 128 tabs"));
        }
        let mut ids = BTreeSet::new();
        for (index, tab) in self.tabs.iter().enumerate() {
            if !ids.insert(&tab.id) {
                return Err(Invalid::new(format!(".tabs.{index}.id"), DUPLICATE));
            }
            if tab
                .destination
                .as_ref()
                .is_some_and(|d| !d.suits(&tab.kind))
            {
                return Err(Invalid::new(
                    format!(".tabs.{index}.destination"),
                    "must be one its kind of tab can show",
                ));
            }
        }
        for (index, id) in self.closed.iter().enumerate() {
            if !ids.insert(id) {
                return Err(Invalid::new(format!(".closed.{index}"), DUPLICATE));
            }
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|id| self.tab(id).is_none())
        {
            return Err(Invalid::new(".selected", "must name an open tab"));
        }
        if encoded_size(self) > MAX_THREAD_BYTES {
            return Err(Invalid::new("", THREAD_TOO_LARGE));
        }
        Ok(())
    }
}

const DUPLICATE: &str = "must name a tab once";
const THREAD_TOO_LARGE: &str = "must be at most 32 KB";

/// The whole section.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ThreadTabsSection {
    /// [`SCHEMA`].
    pub schema: i64,
    /// Each thread once, the most recently changed first.
    pub threads: Vec<ThreadTabs>,
}

impl ThreadTabsSection {
    /// A section of this schema.
    #[must_use]
    pub fn new(threads: Vec<ThreadTabs>) -> Self {
        Self {
            schema: SCHEMA,
            threads,
        }
    }

    /// Reads and checks a section.
    ///
    /// # Errors
    ///
    /// The first broken rule, by its path within the section. It never repeats a value or an
    /// unknown key.
    pub fn decode(value: &Value) -> Result<Self, Invalid> {
        let section = value
            .as_object()
            .filter(|s| s.keys().all(|key| key == "schema" || key == "threads"))
            .ok_or_else(|| Invalid::new("", "must be an object of schema and threads"))?;
        if section.get("schema").and_then(Value::as_i64) != Some(SCHEMA) {
            return Err(Invalid::new(".schema", "must be 1"));
        }
        let threads = section
            .get("threads")
            .and_then(Value::as_array)
            .ok_or_else(|| Invalid::new(".threads", "must be a list"))?;
        if threads.len() > MAX_THREADS {
            return Err(Invalid::new(".threads", "must have at most 500 threads"));
        }
        if encoded_size(value) > MAX_SECTION_BYTES {
            return Err(Invalid::new("", "must be at most 256 KB"));
        }
        let threads = threads
            .iter()
            .enumerate()
            .map(|(index, thread)| {
                let at = format!(".threads.{index}");
                // The Hub stores the value as sent, so that is what must fit.
                if encoded_size(thread) > MAX_THREAD_BYTES {
                    return Err(Invalid::new(at, THREAD_TOO_LARGE));
                }
                // serde's own message can quote the value.
                let thread = ThreadTabs::deserialize(thread)
                    .map_err(|_| Invalid::new(&at, "must hold only safe thread tab fields"))?;
                thread.check().map_err(|error| Invalid {
                    path: format!("{at}{}", error.path),
                    ..error
                })?;
                Ok(thread)
            })
            .collect::<Result<Vec<_>, Invalid>>()?;
        let mut keys = BTreeSet::new();
        if let Some(index) = threads.iter().position(|thread| !keys.insert(thread.key())) {
            return Err(Invalid::new(
                format!(".threads.{index}"),
                "must name each thread once",
            ));
        }
        Ok(Self::new(threads))
    }

    /// Drops the least recently changed threads until the section fits its limits. The first thread
    /// always stays when it passes [`ThreadTabs::check`].
    pub fn evict_to_fit(&mut self) {
        // Each thread adds its own bytes and a comma, on top of the empty section.
        let mut size = encoded_size(&Self::new(Vec::new()));
        let fitting = self
            .threads
            .iter()
            .take(MAX_THREADS)
            .take_while(|thread| {
                size += encoded_size(*thread) + 1;
                size <= MAX_SECTION_BYTES
            })
            .count();
        self.threads.truncate(fitting);
    }
}

/// A broken rule: where, and what must hold there. It never carries the refused value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invalid {
    /// The path from the value checked, such as `.threads.0.selected`, or empty for all of it.
    pub path: String,
    /// What must hold, such as `must name an open tab`.
    pub rule: &'static str,
}

impl Invalid {
    fn new(path: impl Into<String>, rule: &'static str) -> Self {
        Self {
            path: path.into(),
            rule,
        }
    }
}

impl fmt::Display for Invalid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{SECTION}{} {}", self.path, self.rule)
    }
}

impl std::error::Error for Invalid {}

fn encoded_size(value: &impl Serialize) -> usize {
    serde_json::to_vec(value).map_or(usize::MAX, |bytes| bytes.len())
}

// ---- Field rules ----

/// An id is opaque text that may join other ids with colons and percent encoding. It has no
/// parameters, userinfo or address, so a value with their marks is no id.
fn is_owner_id(value: &str) -> bool {
    !value.is_empty()
        && is_plain_address(value, 255)
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.:%~/+!'()*".contains(c))
        && !at_any_layer(value, |text| {
            text.contains(['=', '@', '?', '&', '#', ';'])
                || text.contains("://")
                || labels_secret(text)
                || holds_credential(text)
        })
}

/// 1 to `max` ASCII letters, digits and characters of `extra`, and no credential.
fn is_name(value: &str, max: usize, extra: &str) -> bool {
    (1..=max).contains(&value.len())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
        && !holds_credential(value)
}

/// Control characters, and the marks that make text read differently from what it is.
fn is_hidden(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn is_title(value: &str) -> bool {
    (1..=MAX_TITLE_CHARS).contains(&value.chars().count())
        && value.trim() == value
        && !value.chars().any(is_hidden)
        && !leaks(value)
}

/// Printable ASCII without spaces or backslashes, which browsers read as slashes, and with every
/// percent sign part of an encoding.
fn is_plain_address(value: &str, max: usize) -> bool {
    value.len() <= max
        && value.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
        && value.split('%').skip(1).all(|rest| {
            let mut digits = rest.bytes();
            [digits.next(), digits.next()]
                .iter()
                .all(|digit| digit.is_some_and(|digit| digit.is_ascii_hexdigit()))
        })
}

fn is_web_url(value: &str) -> bool {
    if !is_plain_address(value, MAX_URL_BYTES) {
        return false;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let (authority, target) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    is_authority(authority) && !leaks(target)
}

/// A host name or address with an optional port, and no userinfo.
fn is_authority(value: &str) -> bool {
    let (host, port) = match value.strip_prefix('[') {
        Some(v6) => match v6.split_once(']') {
            Some((host, port)) if host.parse::<std::net::Ipv6Addr>().is_ok() => (host, port),
            _ => return false,
        },
        None => {
            let (host, port) = value.split_at(value.find(':').unwrap_or(value.len()));
            let named = host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
            if !named {
                return false;
            }
            (host, port)
        }
    };
    let port_fits = port.is_empty()
        || port.strip_prefix(':').is_some_and(|port| {
            port.bytes().all(|b| b.is_ascii_digit()) && port.parse::<u16>().is_ok_and(|p| p > 0)
        });
    !host.is_empty() && port_fits && !holds_credential(host)
}

/// Two or more path segments as the forge's address has them, so a space is `%20`.
fn is_repository(value: &str) -> bool {
    let decoded = percent_decoded(value).unwrap_or_else(|| value.to_owned());
    let segments = |path: &str| path.split('/').count();
    is_plain_address(value, MAX_PATH_BYTES)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.~%/".contains(&b))
        && segments(value) >= 2
        && segments(&decoded) == segments(value)
        && is_project_path(&decoded)
}

fn is_project_path(value: &str) -> bool {
    value.len() <= MAX_PATH_BYTES
        && value.trim() == value
        && !value.starts_with('~')
        && !value.contains('\\')
        && !value.chars().any(is_hidden)
        && value.as_bytes().get(1) != Some(&b':')
        // An empty segment is a leading, trailing or doubled slash, or no path at all.
        && value.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && !leaks(value)
}

fn is_panel_route(value: &str) -> bool {
    if !is_plain_address(value, MAX_PATH_BYTES)
        || !value.starts_with('/')
        || value.starts_with("//")
        || leaks(value)
    {
        return false;
    }
    let path = value.split(['?', '#']).next().unwrap_or_default();
    let path = percent_decoded(path).unwrap_or_else(|| path.to_owned());
    !path.contains('\\') && !path.split('/').any(|part| matches!(part, "." | ".."))
}

// ---- Credentials ----

/// How many layers of percent encoding are read. An ordinary link nests one address in another.
const MAX_ENCODING_LAYERS: usize = 4;

/// Whether `text` could carry a credential or private payload: a sensitive parameter, userinfo or
/// a known token form, at any layer of percent encoding. It errs towards yes.
fn leaks(text: &str) -> bool {
    at_any_layer(text, |text| {
        names_secret(text) || holds_userinfo(text) || holds_credential(text)
    })
}

/// Whether `found` holds for `text` at any layer of its percent encoding. So does text that has too
/// many layers or decodes to no text. Characters that do not show cannot split a name.
fn at_any_layer(text: &str, found: impl Fn(&str) -> bool) -> bool {
    let shown = |c: &char| {
        c.is_whitespace()
            || !(is_hidden(*c)
                || matches!(
                    c,
                    '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}'
                ))
    };
    let mut text = Cow::Borrowed(text);
    for _ in 0..MAX_ENCODING_LAYERS {
        let read: String = text.chars().filter(shown).collect();
        if read.contains(char::REPLACEMENT_CHARACTER) || found(&read) {
            return true;
        }
        match percent_decoded(&text) {
            Some(decoded) => text = Cow::Owned(decoded),
            None => return false,
        }
    }
    true
}

/// `text` with its percent encoding read once, or `None` when it has none.
fn percent_decoded(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let hex = |at: usize| {
        let digit = bytes.get(at).and_then(|b| char::from(*b).to_digit(16))?;
        u8::try_from(digit).ok()
    };
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        match (byte, hex(at + 1), hex(at + 2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push(high * 16 + low);
                at += 3;
            }
            _ => {
                decoded.push(byte);
                at += 1;
            }
        }
    }
    (decoded.len() < bytes.len()).then(|| String::from_utf8_lossy(&decoded).into_owned())
}

/// Whether a sensitive name is given a value, `token=…` or `"password": "…"`, or a parameter is
/// given a database statement.
fn names_secret(text: &str) -> bool {
    text.match_indices(['=', ':', '\u{ff1d}', '\u{ff1a}'])
        .any(|(at, mark)| {
            let before = text[..at].trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            let name = before
                .rsplit(|c: char| !(c.is_ascii_alphanumeric() || "_-.+$[".contains(c)))
                .next()
                .unwrap_or_default();
            let value = &text[at + mark.len()..];
            is_sensitive_name(name, value) || (mark == "=" && is_statement(value))
        })
}

/// A name that holds one of these names a credential, however it is joined, cased or numbered:
/// `reset_key`, `apiKey1`, `codeverifier`. `xamz` and `xgoog` sign storage addresses.
const CREDENTIALS: [&str; 20] = [
    "token",
    "secret",
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "credential",
    "signature",
    "session",
    "cookie",
    "bearer",
    "csrf",
    "xsrf",
    "saml",
    "jwt",
    "nonce",
    "assertion",
    "verifier",
    "xamz",
    "xgoog",
];
/// Credentials too short to look for inside other words: a word of the name, or its end.
const SHORT_CREDENTIALS: [&str; 6] = ["sig", "sid", "pass", "pw", "pin", "otp"];
/// What a parameter may not carry besides: one-time codes and invitations, and the `bridge` and
/// `bridge_hub` that Conn adds to a panel's address.
const PRIVATE: [&str; 6] = ["code", "invite", "ticket", "bridge", "sql", "graphql"];
/// Names of a query, a command or unsaved text, at the start or end of a parameter's name.
const PAYLOADS: [&str; 11] = [
    "query",
    "queries",
    "statement",
    "payload",
    "command",
    "cmd",
    "body",
    "content",
    "draft",
    "prompt",
    "script",
];
/// Ordinary words that only contain a sensitive one. Each counts as a whole word and nothing else:
/// `author_id` names a person, and `author_secret` and `code_credential` a credential.
const ORDINARY: [&str; 6] = [
    "author", "keyword", "keyboard", "codebase", "codec", "unicode",
];

fn is_sensitive_name(name: &str, value: &str) -> bool {
    let joined = joined_name(name);
    let stem = stem(&joined);
    // `state=open` filters a list. An OAuth `state` is an opaque value.
    let is_opaque = || {
        let value = value.split(['&', '#', ';']).next().unwrap_or_default();
        value.len() > 16 || value.bytes().any(|b| b.is_ascii_digit() || b == b'%')
    };
    joined.contains("auth")
        || joined.contains("key")
        || CREDENTIALS.iter().any(|part| joined.contains(part))
        || PRIVATE.iter().any(|part| joined.contains(part))
        || SHORT_CREDENTIALS
            .iter()
            .any(|name| ends_with_name(stem, name))
        || words(name).any(|word| {
            let mut names = SHORT_CREDENTIALS.iter().chain(&PAYLOADS);
            names.any(|name| is_name_or_plural(self::stem(&word), name))
        })
        || PAYLOADS
            .iter()
            .any(|name| joined.starts_with(name) || ends_with_name(stem, name))
        || (stem.ends_with("state") && is_opaque())
}

/// `name` without the number at its end.
fn stem(name: &str) -> &str {
    name.trim_end_matches(|c: char| c.is_ascii_digit())
}

fn is_name_or_plural(word: &str, name: &str) -> bool {
    word == name || word.strip_suffix('s') == Some(name)
}

fn ends_with_name(stem: &str, name: &str) -> bool {
    stem.ends_with(name)
        || stem
            .strip_suffix('s')
            .is_some_and(|one| one.ends_with(name))
}

/// `name` in lowercase without its separators and ordinary words.
fn joined_name(name: &str) -> String {
    words(name)
        .filter(|word| !ORDINARY.iter().any(|name| is_name_or_plural(word, name)))
        .collect()
}

/// The words of a `snake_case`, `kebab-case` or `camelCase` name, in lowercase.
fn words(name: &str) -> impl Iterator<Item = String> {
    let mut words = vec![String::new()];
    let mut was_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() || (was_lower && c.is_ascii_uppercase()) {
            words.push(String::new());
        }
        if c.is_ascii_alphanumeric()
            && let Some(word) = words.last_mut()
        {
            word.push(c.to_ascii_lowercase());
        }
        was_lower = c.is_ascii_lowercase();
    }
    words.into_iter().filter(|word| !word.is_empty())
}

/// Whether a parameter's value starts a database statement, such as `SELECT 1` or `(select*from`.
fn is_statement(value: &str) -> bool {
    const VERBS: [&str; 11] = [
        "select", "insert", "update", "delete", "create", "alter", "drop", "truncate", "with",
        "explain", "pragma",
    ];
    let value = value.trim_start_matches(|c: char| !c.is_ascii_alphanumeric() && c != '&');
    let end = value
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(value.len());
    let (verb, rest) = value.split_at(end);
    VERBS.iter().any(|known| verb.eq_ignore_ascii_case(known))
        && rest.starts_with(|c: char| c.is_whitespace() || "+*(/\"'`[".contains(c))
}

/// Whether a part of a joined id labels the next one as a secret: `password:…`, `apiKey1/…`. Only
/// the end of a label counts, so ids of projects such as `auth-service` or `token-tools` pass. A
/// mark that is still percent encoded joins nothing yet: the next layer reads it.
fn labels_secret(id: &str) -> bool {
    let mut parts = id
        .split(|c: char| !(c.is_ascii_alphanumeric() || c.is_whitespace() || "_-.%".contains(c)))
        .filter(|part| !part.is_empty())
        .peekable();
    while let Some(part) = parts.next() {
        let label = joined_name(part);
        let stem = stem(&label);
        let names_one = |stem: &str| {
            ["key", "auth", "authorization"]
                .iter()
                .chain(&CREDENTIALS)
                .chain(&SHORT_CREDENTIALS)
                .any(|name| ends_with_name(stem, name))
        };
        if parts.peek().is_some()
            && (names_one(stem) || stem.strip_suffix("id").is_some_and(names_one))
        {
            return true;
        }
    }
    false
}

/// Whether an address in `text` has userinfo: `://user@host`, or `user:password@host`.
fn holds_userinfo(text: &str) -> bool {
    let ends = |c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '&');
    let in_authority = text
        .split("://")
        .skip(1)
        .any(|rest| rest.split(ends).next().is_some_and(|a| a.contains('@')));
    in_authority
        || text.split(ends).any(|word| {
            word.rsplit_once('@').is_some_and(|(user, host)| {
                !host.is_empty()
                    && user
                        .split_once(':')
                        .is_some_and(|(_, password)| !password.is_empty())
            })
        })
}

/// The forms of well-known tokens. Each is long, so a short word with the same start passes.
const TOKEN_STARTS: [&str; 22] = [
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-",
    "sk_",
    "rk_",
    "pk_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxs-",
    "xapp-",
    "npm_",
    "hf_",
    "AKIA",
    "ASIA",
    "AIza",
    "eyJ",
];
const MIN_TOKEN_BYTES: usize = 20;

fn holds_credential(text: &str) -> bool {
    let words = || text.split(|c: char| !(c.is_ascii_alphanumeric() || "_-.".contains(c)));
    let token = words().any(|word| {
        word.len() >= MIN_TOKEN_BYTES && TOKEN_STARTS.iter().any(|start| word.starts_with(start))
    });
    token
        || text.contains("-----BEGIN")
        || words()
            .zip(words().skip(1))
            .any(|(word, next)| word.eq_ignore_ascii_case("bearer") && next.len() >= 8)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "a failed unwrap fails the test")]
mod tests {
    use serde_json::json;

    use super::*;

    const ORDINARY_URLS: [&str; 11] = [
        "https://example.test/list?page=2&view=board&filter=open&sort=-updated&keyword=tabs",
        "https://example.test/search?q=is%3Aopen+selected+tabs&author=sam&columns=name%2Csize",
        "https://example.test",
        "http://localhost:5173/tasks?tab=board&page=2#top",
        "http://[::1]:8080/",
        "https://github.com/acme/app/issues?q=is%3Aopen&state=open&author=sam",
        "https://github.com/acme/app/commit/35d0b22f0cdcfefe5c3275adcff2fc30ea97a7c9",
        "https://docs.example.test/settings/tokens",
        "https://npm.example.test/package/@scope/name",
        "https://example.test/#/reports?from=2026-01-01",
        "https://example.test/go?to=https%3A%2F%2Fother.test%2Fa%3Fb%3Dc",
    ];

    const UNSAFE_URLS: [&str; 37] = [
        "https://example.test/reset?reset_key=synthetic",
        "https://example.test/reset?custom-key=synthetic",
        "https://example.test/reset?resetKey=synthetic",
        "https://example.test/reset?resetkey=synthetic",
        "https://example.test/reset?reset%5Fkey=synthetic",
        "https://example.test/reset?reset_%6Bey=synthetic",
        "https://example.test/reset?go=%2Fa%3Freset%255Fkey%3Dsynthetic",
        "https://example.test/reset?login_code=synthetic",
        "http://localhost:5173/?bridge=http%3A%2F%2F127.0.0.1%3A4000",
        "http://localhost:5173/?bridge_hub=https%3A%2F%2Fhub.test",
        "https://example.test/run?query=SELECT%201",
        "https://example.test/run?q=select+*+from+users",
        "https://example.test/run?db_pwd=synthetic",
        "https://sam:synthetic@example.test/",
        "https://synthetic@example.test/",
        "https://example.test/?access_token=synthetic",
        "https://example.test/?ACCESS%5FTOKEN=synthetic",
        "https://example.test/#access_token=synthetic",
        "https://example.test/#/cb?id_token=synthetic",
        "https://example.test/cb?code=synthetic&state=open",
        "https://example.test/cb?state=af0ifjsldkj1",
        "https://example.test/?a=1;api-key=synthetic",
        "https://example.test/?X-Amz-Signature=synthetic",
        "https://example.test/?user%5Bpassword%5D=synthetic",
        "https://example.test/?sql=select%201",
        "https://example.test/?data=%7B%22token%22%3A%22synthetic%22%7D",
        "https://example.test/go?to=https%3A%2F%2Fsam%3Asynthetic%40other.test%2F",
        "https://example.test/go?to=https%253A%252F%252Fo.test%252F%253Fsecret%253Dx",
        "https://example.test/ghp_syntheticsyntheticsynthetic",
        "https://example.test/?v=eyJzeW50aGV0aWMi.eyJzeW50aGV0aWMi.c2ln",
        "https://example.test\\@other.test/",
        "https://exa mple.test/",
        "https:///path",
        "https://example.test:0/",
        "file:///etc/hosts",
        "javascript:alert(1)",
        "data:text/html,hello",
    ];

    #[test]
    fn ordinary_addresses_are_kept_whole_and_unsafe_ones_refused_whole() {
        for url in ORDINARY_URLS {
            assert_eq!(WebUrl::new(url).unwrap().as_str(), url);
        }
        for url in UNSAFE_URLS {
            assert_eq!(WebUrl::new(url), None, "{url}");
        }
        assert!(WebUrl::new(&format!("https://example.test/{}", "a".repeat(2048))).is_none());

        for route in ["/", "/tasks/12?view=board&sort=name", "/a#b"] {
            assert!(PanelRoute::new(route).is_some(), "{route}");
        }
        for route in [
            "",
            "tasks",
            "//other.test/",
            "/\\other.test",
            "/a/../b",
            "/a/%2e%2e/b",
            "/a?session_id=synthetic",
            "/reset?reset_key=synthetic",
            "/run?query=SELECT%201",
            "/?bridge_hub=synthetic",
            "https://other.test/",
            "/a b",
        ] {
            assert!(PanelRoute::new(route).is_none(), "{route}");
        }

        for path in ["src/main.rs", "docs/Guide für alle.md", ".env", "a:b.md"] {
            // A drive letter is one character before a colon.
            assert_eq!(ProjectPath::new(path).is_some(), path != "a:b.md", "{path}");
        }
        for path in [
            "",
            "/etc/hosts",
            "~/notes",
            "a/../b",
            "a//b",
            "a\\b",
            "C:/x",
            "a\n",
        ] {
            assert!(ProjectPath::new(path).is_none(), "{path:?}");
        }
    }

    #[test]
    fn titles_are_one_safe_line() {
        let title = |text: &str| Title::from_text(text).map(String::from);
        assert_eq!(
            title("  Pull request\n#12 "),
            Some("Pull request #12".into())
        );
        assert_eq!(title(&"é".repeat(300)), Some("é".repeat(200)));
        assert_eq!(title(" \u{202e} "), None);
        for text in [
            "token=synthetic",
            "reset_key=synthetic",
            "https://example.test/?password=synthetic",
            "https://sam:synthetic@example.test",
            "Authorization: Bearer synthetic-value",
            "curl -H bearer synthetic-value",
            "-----BEGIN PRIVATE KEY-----",
        ] {
            assert_eq!(title(text), None, "{text}");
        }
        let hidden_past_the_cut = format!("{} token=synthetic", "a".repeat(250));
        assert_eq!(title(&hidden_past_the_cut), None);
    }

    /// Every name that was ever protected stays protected, in every spelling a page may use.
    #[test]
    fn a_protected_name_is_refused_in_every_spelling() {
        let names = [
            "token",
            "secret",
            "password",
            "passwd",
            "passphrase",
            "pwd",
            "credential",
            "credentials",
            "signature",
            "session",
            "sessionid",
            "cookie",
            "bearer",
            "csrf",
            "xsrf",
            "saml",
            "jwt",
            "nonce",
            "assertion",
            "verifier",
            "codeverifier",
            "auth",
            "authorization",
            "key",
            "apikey",
            "accesskey",
            "privatekey",
            "accountkey",
            "resetkey",
            "customkey",
            "keyid",
            "code",
            "invite",
            "ticket",
            "bridge",
            "bridgehub",
            "sig",
            "sid",
            "pass",
            "pw",
            "pin",
            "otp",
            "sql",
            "query",
            "graphql",
            "statement",
            "payload",
            "command",
            "cmd",
            "body",
            "content",
            "contents",
            "draft",
            "prompt",
            "script",
            "xamzexpires",
            "xgoogdate",
        ];
        let encoded =
            |text: &str| -> String { text.bytes().map(|byte| format!("%{byte:02X}")).collect() };
        for name in names {
            let mut capital = name.to_owned();
            capital[..1].make_ascii_uppercase();
            let spellings = [
                name.to_owned(),
                name.to_ascii_uppercase(),
                format!("{name}1"),
                format!("{name}_2"),
                format!("{name}s"),
                format!("my_{name}"),
                format!("my-{name}"),
                format!("my.{name}"),
                format!("my{name}"),
                format!("my{capital}"),
                format!("{name}[]"),
                format!("user[{name}]"),
                format!("{name}*"),
                format!("{}%C2%AD{}", &name[..1], &name[1..]),
                format!("{}%00{}", &name[..1], &name[1..]),
                encoded(name),
                encoded(&format!("my_{name}1")),
                encoded(&encoded(name)),
            ];
            for name in spellings {
                for parameter in [
                    format!("?{name}=synthetic"),
                    format!("?page=2&{name}=synthetic"),
                    format!("#/a?{name}=synthetic"),
                    format!("?to={}", encoded(&format!("/a?{name}=synthetic"))),
                    format!(
                        "?data={}",
                        encoded(&format!("{{\"{name}\":\"synthetic\"}}"))
                    ),
                ] {
                    let url = format!("https://example.test/a{parameter}");
                    assert_eq!(WebUrl::new(&url), None, "{url}");
                    assert_eq!(Title::from_text(&url), None, "{url}");
                    let route = format!("/a{parameter}");
                    assert_eq!(PanelRoute::new(&route), None, "{route}");
                }
                for title in [
                    format!("{name}=synthetic"),
                    format!("Sign in ({name} : synthetic)"),
                ] {
                    assert_eq!(Title::from_text(&title), None, "{title}");
                }
            }
        }
    }

    /// Parts that only spell an ordinary word together hide nothing.
    #[test]
    fn joined_names_hide_no_credential() {
        for name in [
            "author_secret",
            "authorSecret",
            "authorsecret",
            "author-signature",
            "code_credential",
            "codecredential",
            "access_key_board",
            "accesskey-board",
            "key_word",
            "1graphqlid",
        ] {
            assert_eq!(
                PanelRoute::new(&format!("/a?{name}=synthetic")),
                None,
                "{name}"
            );
            assert_eq!(
                Title::from_text(&format!("{name}=synthetic")),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn ordinary_parameters_and_values_are_kept() {
        for name in [
            "page",
            "view",
            "filter",
            "filters",
            "sort",
            "order",
            "tab",
            "q",
            "limit",
            "offset",
            "from",
            "to",
            "type",
            "status",
            "state",
            "label",
            "lang",
            "assignee",
            "author",
            "authors",
            "author_id",
            "milestone",
            "group",
            "date",
            "keyword",
            "keywords",
            "keyboard",
            "columns",
            "id",
            "project",
            "branch",
            "version",
            "pinned",
            "signed",
            "codec",
            "search",
            "since",
            "design",
            "option",
            "description",
            "per_page",
            "sortBy",
            "filter[status]",
        ] {
            for value in ["open", "with-tabs", "selected", "updates"] {
                let route = format!("/a?{name}={value}");
                assert!(PanelRoute::new(&route).is_some(), "{route}");
                assert!(WebUrl::new(&format!("https://example.test{route}")).is_some());
            }
        }
        for statement in [
            "SELECT%201",
            "select*from%20t",
            "(SELECT%201)",
            "%22select%22",
            "with+t+as+(1)",
            "SELECT%0A1",
            "SELECT/**/1",
            "explain%20select%201",
            "update%20t",
        ] {
            let route = format!("/a?q={statement}");
            assert_eq!(PanelRoute::new(&route), None, "{route}");
        }
        // An encoding browsers would guess at could hide a name.
        for route in [
            "/a?to%ken=synthetic",
            "/a?to%FFken=synthetic",
            "/a%",
            "/a?b=%4",
        ] {
            assert_eq!(PanelRoute::new(route), None, "{route}");
        }
    }

    #[test]
    fn owners_and_tabs_have_ids_not_secrets() {
        for id in [
            "thread-1",
            "0f2eb5a3-17c3-45d8-831a-e78b17f6c3d7",
            "thread:subagent:c6f9b9caff4a69b0",
            "thread:auth-service:token-tools:keyboard:claude-code:7",
            "thread:project:project%3AMy%20key%20project%3Aa",
            "thread:fixture:command_output:project:project%3Afixture%3Atodo%3Af2604e9d:0f2eb5a3",
        ] {
            assert_eq!(ThreadId::new(id).as_ref().map(ThreadId::as_str), Some(id));
            assert_eq!(EnvironmentId::new(id).is_some(), !id.contains(':'), "{id}");
        }
        for id in [
            "",
            "a b",
            "token=synthetic",
            "token%3Dsynthetic",
            "thread:access_token:synthetic",
            "thread:access_token%3Asynthetic",
            "https://sam:synthetic@example.test/",
            "https://example.test/",
            "a?reset_key",
            "password:synthetic",
            "passwords:synthetic",
            "pwd:synthetic",
            "apiKey1:synthetic",
            "codeverifier:synthetic",
            "thread:jwt:synthetic",
            "thread:session:synthetic",
            "thread:session_id:synthetic",
            "authorization:synthetic",
            "token/synthetic",
            "token%2Fsynthetic",
            "to%C2%ADken%3Asynthetic",
            "token|synthetic",
            "token%synthetic",
            "token,synthetic",
            "token\u{ff1d}synthetic",
            "{\"token\":\"synthetic\"}",
            "ghp_syntheticsyntheticsynthetic",
        ] {
            assert_eq!(ThreadId::new(id), None, "{id}");
            assert_eq!(EnvironmentId::new(id), None, "{id}");
        }
        assert!(TabId::new("addon:token-usage").is_some());
        assert_eq!(TabId::new("password:synthetic"), None);
    }

    #[test]
    fn a_pull_request_names_its_forge() {
        let target = |host, repository| {
            let target = Destination::pull_request(host, repository, 7)?;
            let json = serde_json::to_string(&target).unwrap();
            assert_eq!(serde_json::from_str::<Destination>(&json).unwrap(), target);
            Some(target)
        };
        let github = target("github.com", "acme/app");
        assert!(github.is_some());
        assert_ne!(github, target("git.example.test:8443", "acme/app"));
        assert_eq!(github, target("GitHub.com", "acme/app"));
        for repository in [
            "group/subgroup/team/app",
            "org/My%20Project/_git/app",
            "projects/APP/repos/app",
        ] {
            assert!(
                target("gitlab.example.test", repository).is_some(),
                "{repository}"
            );
        }
        for host in [
            "",
            "sam:synthetic@github.com",
            "github.com/a",
            "github.com?token=a",
        ] {
            assert_eq!(target(host, "acme/app"), None, "{host}");
        }
        for repository in [
            "app",
            "acme//app",
            "acme/../app",
            "acme/%2e%2e/app",
            "acme/a%2Fb",
            "acme/app?token=synthetic",
            "acme/app/ghp_syntheticsyntheticsynthetic",
            "acme/token%3Dsynthetic",
        ] {
            assert_eq!(target("github.com", repository), None, "{repository}");
        }
    }

    #[test]
    fn a_thread_is_measured_as_it_was_sent() {
        let tabs: Vec<Value> = (0..MAX_TABS)
            .map(|n| {
                json!({"id": format!("{n:080}"), "kind": "browser", "title": "x".repeat(200),
                    "destination": null})
            })
            .collect();
        let thread = json!({"environmentId": "env", "threadId": "t", "tabs": tabs});
        assert!(encoded_size(&thread) > MAX_THREAD_BYTES);
        let read: ThreadTabs = serde_json::from_value(thread.clone()).unwrap();
        assert_eq!(read.check(), Ok(()), "it fits only without its nulls");
        let error = ThreadTabsSection::decode(&json!({"schema": 1, "threads": [thread]}));
        assert_eq!(error.unwrap_err().path, ".threads.0");
    }

    fn thread(id: &str) -> Value {
        json!({
            "environmentId": "env", "threadId": id,
            "tabs": [
                {"id": "b1", "kind": "browser", "title": "Docs",
                    "destination": {"type": "url", "url": "https://example.test/?page=2"}},
                {"id": "file:1", "kind": "file",
                    "destination": {"type": "file", "path": "src/main.rs", "line": 4}},
                {"id": "file:2", "kind": "file",
                    "destination": {"type": "document", "project": "orbit", "entry": 341}},
                {"id": "pull-requests", "kind": "pull-requests",
                    "destination": {"type": "pullRequest", "host": "github.com", "repository": "acme/app", "number": 7}},
                {"id": "terminal", "kind": "terminal",
                    "destination": {"type": "terminal", "terminalId": "term-1"}},
                {"id": "addon:later", "kind": "addon:later",
                    "destination": {"type": "route", "route": "/a?view=b"}},
                {"id": "files", "kind": "files"},
                {"id": "diff", "kind": "diff"},
                {"id": "database", "kind": "database"},
                {"id": "device", "kind": "device"},
            ],
            "selected": "file:1",
            "closed": ["old"],
        })
    }

    #[test]
    fn a_section_reads_back_as_it_was_written() {
        let value = json!({"schema": 1, "threads": [thread("t1"), thread("t2")]});
        let section = ThreadTabsSection::decode(&value).unwrap();
        assert_eq!(serde_json::to_value(&section).unwrap(), value);
        assert_eq!(section.threads[0].tabs.len(), 10);
    }

    #[test]
    fn a_broken_section_is_refused_without_repeating_it() {
        let marker = "synthetic-marker";
        let broken = |pointer: &str, replacement: Value| {
            let mut value = json!({"schema": 1, "threads": [thread("t1")]});
            let (parent, key) = pointer.rsplit_once('/').unwrap();
            let parent = value.pointer_mut(parent).unwrap();
            match parent {
                Value::Array(items) => items[key.parse::<usize>().unwrap()] = replacement,
                parent => parent[key] = replacement,
            }
            let error = ThreadTabsSection::decode(&value).unwrap_err();
            assert!(!error.to_string().contains(marker), "{error}");
            error.path
        };
        assert_eq!(broken("/schema", json!(2)), ".schema");
        assert_eq!(broken("/synthetic-marker", json!(1)), "");
        for (pointer, replacement) in [
            ("/threads/0/synthetic-marker", json!(1)),
            ("/threads/0/environmentId", json!(format!("a:{marker}"))),
            ("/threads/0/environmentId", json!(format!("token={marker}"))),
            (
                "/threads/0/threadId",
                json!(format!("https://sam:{marker}@example.test/")),
            ),
            (
                "/threads/0/tabs/3/destination/host",
                json!(format!("{marker}@example.test")),
            ),
            ("/threads/0/tabs/3/destination/url", json!(marker)),
            ("/threads/0/tabs/0/kind", json!(marker)),
            ("/threads/0/tabs/0/kind", json!(format!("addon:{marker}!"))),
            ("/threads/0/tabs/0/title", json!(format!("token={marker}"))),
            ("/threads/0/tabs/0/url", json!(marker)),
            ("/threads/0/tabs/1/destination/line", json!(marker)),
            ("/threads/0/tabs/1/destination/line", json!(0)),
            ("/threads/0/tabs/1/destination/contents", json!(marker)),
            ("/threads/0/tabs/4/destination/attachToken", json!(marker)),
        ] {
            assert_eq!(broken(pointer, replacement), ".threads.0", "{pointer}");
        }
        assert_eq!(
            broken("/threads/0/selected", json!(marker)),
            ".threads.0.selected"
        );
        assert_eq!(
            broken("/threads/0/closed", json!(["b1"])),
            ".threads.0.closed.0"
        );
        assert_eq!(
            broken("/threads/0/tabs/9/id", json!("b1")),
            ".threads.0.tabs.9.id"
        );
        assert_eq!(
            broken("/threads/0/tabs/0/kind", json!("files")),
            ".threads.0.tabs.0.destination"
        );
        let twice = json!({"schema": 1, "threads": [thread("t1"), thread("t1")]});
        assert_eq!(
            ThreadTabsSection::decode(&twice).unwrap_err().path,
            ".threads.1"
        );
    }

    #[test]
    fn a_full_section_evicts_from_its_end() {
        let threads: Vec<ThreadTabs> = (0..MAX_THREADS + 5)
            .map(|n| serde_json::from_value(thread(&n.to_string())).unwrap())
            .collect();
        let mut section = ThreadTabsSection::new(threads.clone());
        section.evict_to_fit();
        let kept = section.threads.len();
        assert_eq!(section.threads, threads[..kept]);
        let size = encoded_size(&section);
        assert!(size <= MAX_SECTION_BYTES);
        assert!(size + encoded_size(&threads[kept]) + 1 > MAX_SECTION_BYTES);
        let value = serde_json::to_value(&section).unwrap();
        assert_eq!(ThreadTabsSection::decode(&value), Ok(section));
    }
}
