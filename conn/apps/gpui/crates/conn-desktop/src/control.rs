//! `conn://` / `orbit://` deep link parser, workspace matching, and Unix domain control socket
//! matching Conn's `packages/contracts/src/desktopAppActivation.ts`,
//! `packages/shared/src/desktopAppControl.ts`, `apps/desktop/src/app/workspaceLink.ts`, and
//! `apps/desktop/src/app/DesktopAppActivation.ts`.
//!
//! Rooms, Orbit CLI, and macOS URL handlers use this protocol to focus Conn, switch workspaces
//! (`select-workspace`, `conn://workspace/<name>`), or jump directly to a thread (`open-thread`,
//! `conn://thread/<id>`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};

/// Wire version matching `DESKTOP_APP_ACTIVATION_PROTOCOL_VERSION`.
pub const DESKTOP_APP_ACTIVATION_PROTOCOL_VERSION: u8 = 1;

const MAX_REQUEST_BYTES: usize = 64 * 1024;
const SOCKET_READ_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_HANDLE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_MACOS_UNIX_PATH_BYTES: usize = 103;

/// The schemes Conn and Orbit write their links in. Conn's own are for threads, Orbit's for the
/// Hub's objects (documents, tasks); both are read for either, so older links keep opening.
const LINK_SCHEMES: [&str; 4] = ["conn", "conn-dev", "orbit", "orbit-dev"];

/// Parsed desktop deep link (`conn://` or `orbit://`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepLink {
    /// `conn://workspace/<name>` or `conn://workspace/` (`"all"`).
    Workspace(String),
    /// `conn://thread/<id>[?environment=<id>]` or `conn://open-thread?threadId=<id>&environmentId=<id>`.
    Thread {
        thread_id: String,
        environment_id: Option<String>,
    },
    /// `conn://open-workspace?path=<abs-path>` or `conn://workspace-root?path=<abs-path>`.
    WorkspaceRoot(String),
    /// `orbit://document/<project>/<entry>` (also `orbit-dev://`, `conn://`, `conn-dev://`): an
    /// Orbit Project document to open read-only in the Files panel.
    Document(DocumentLink),
    /// `orbit://task/<id>` (also `orbit-dev://`, `conn://`, `conn-dev://`): an Orbit task to open
    /// in Mission Control. Hub writes these links (`[Title](orbit://task/42)`).
    Task(i64),
}

/// An Orbit Project document a link names: `<scheme>://document/<project>/<entry>`, where the
/// scheme is `conn`, `conn-dev`, `orbit` or `orbit-dev`, the project is a slug or a positive
/// numeric id (`^[A-Za-z0-9_-]{1,63}$`) and the entry a positive integer.
///
/// The Hub's own URL of a document names it too ([`conn_orbit::document_of_url`]): stored messages
/// hold `https://hub.orbit/api/v1/projects/<project>/documents/<entry>/content`.
///
/// Only the exact host `document` counts, so the app's own `conn://document-start` and
/// `conn://annotations` labels never read as one. A query or fragment is ignored for now, so a
/// later `?version=` or `#L10` still opens the document.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DocumentLink {
    pub project: String,
    pub entry: u64,
}

const DOCUMENT_HOST: &str = "document/";
/// The longest Project slug Hub accepts.
const MAX_DOCUMENT_PROJECT_LEN: usize = 63;

/// Reads a whole string as an Orbit document link, or `None`. Surrounding whitespace is ignored;
/// whitespace, angle brackets, parentheses or quotes inside are not (see
/// [`is_thread_link_terminator`]), so a link cut out of prose reads the same as a Markdown
/// destination.
#[must_use]
pub fn parse_document_link(raw: &str) -> Option<DocumentLink> {
    let raw = raw.trim();
    if raw.chars().any(is_thread_link_terminator) {
        return None;
    }
    let (project, entry) = scheme_document(raw).or_else(|| conn_orbit::document_of_url(raw))?;
    let project_ok = (1..=MAX_DOCUMENT_PROJECT_LEN).contains(&project.len())
        && project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    let digits = entry.as_bytes();
    let entry_ok = !digits.is_empty() && digits[0] != b'0' && digits.iter().all(u8::is_ascii_digit);
    if !project_ok || !entry_ok {
        return None;
    }
    Some(DocumentLink {
        project,
        entry: entry.parse().ok()?,
    })
}

/// The two path segments of a `<scheme>://document/<project>/<entry>` link.
fn scheme_document(raw: &str) -> Option<(String, String)> {
    let (scheme, rest) = raw.split_once("://")?;
    if !LINK_SCHEMES
        .iter()
        .any(|candidate| scheme.eq_ignore_ascii_case(candidate))
    {
        return None;
    }
    let head = rest.get(..DOCUMENT_HOST.len())?;
    if !head.eq_ignore_ascii_case(DOCUMENT_HOST) {
        return None;
    }
    let path = rest[DOCUMENT_HOST.len()..].split(['?', '#']).next()?;
    let path = path.strip_suffix('/').unwrap_or(path);
    let (project, entry) = path.split_once('/')?;
    Some((project.to_owned(), entry.to_owned()))
}

/// Whether `text` at `at` starts a document link scheme (`conn://document/`, `conn-dev://…`,
/// `orbit://…`, `orbit-dev://…`) or a Hub Project URL, case-insensitively. Prose scanners use it to
/// find bare links.
#[must_use]
pub fn starts_document_link(text: &str) -> bool {
    conn_orbit::starts_document_url(text)
        || LINK_SCHEMES.iter().any(|scheme| {
            let prefix_len = scheme.len() + 3 + DOCUMENT_HOST.len();
            text.get(..prefix_len).is_some_and(|head| {
                head.get(..scheme.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(scheme))
                    && head[scheme.len()..].eq_ignore_ascii_case(&format!("://{DOCUMENT_HOST}"))
            })
        })
}

/// A thread a link names: `conn://thread/<environmentId>/<threadId>` (also `conn-dev://`, and
/// the older `orbit://` and `orbit-dev://`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLink {
    /// The environment the thread lives on; `None` for a deep link that names only the thread.
    pub environment_id: Option<String>,
    pub thread_id: String,
}

/// Where a thread link starts, in lowercase: the prefixes [`starts_thread_link`] and
/// [`find_thread_link`] match case-insensitively.
const THREAD_LINK_PREFIXES: [&str; 4] = [
    "conn://thread/",
    "conn-dev://thread/",
    "orbit://thread/",
    "orbit-dev://thread/",
];

/// The thread link prefix `text` starts with, case-insensitively.
fn thread_link_prefix(text: &str) -> Option<&'static str> {
    THREAD_LINK_PREFIXES.iter().copied().find(|prefix| {
        text.get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
    })
}

/// Whether `text` starts with a thread link prefix (`conn://thread/`, `conn-dev://thread/`,
/// `orbit://thread/` or `orbit-dev://thread/`), in any case. Prose scanners use it to find bare
/// links; whether the rest is a link is [`parse_thread_link`]'s call.
#[must_use]
pub fn starts_thread_link(text: &str) -> bool {
    thread_link_prefix(text).is_some()
}

/// The byte offset of the first thread link prefix (see [`starts_thread_link`]) in `text` at or
/// after `from`, in any case.
#[must_use]
pub fn find_thread_link(text: &str, from: usize) -> Option<usize> {
    let rest = text.get(from..)?;
    // ASCII lowercasing keeps every byte offset where it was.
    let lower = rest.to_ascii_lowercase();
    THREAD_LINK_PREFIXES
        .iter()
        .filter_map(|prefix| lower.find(prefix))
        .min()
        .map(|offset| from + offset)
}

/// Whether `url` uses a Conn or Orbit scheme (`conn:`, `conn-dev:`, `orbit:`, `orbit-dev:`),
/// case-insensitively, including routes no parser knows. Such a link opens in the app or nowhere:
/// handing it to the system lets macOS start whichever app claims the scheme, such as an old Conn
/// build.
#[must_use]
pub fn is_conn_scheme(url: &str) -> bool {
    url.trim_start().split_once(':').is_some_and(|(scheme, _)| {
        LINK_SCHEMES
            .iter()
            .any(|candidate| scheme.eq_ignore_ascii_case(candidate))
    })
}

/// Whether `url` is an absolute `http://` or `https://` address, the only kind Conn hands to the
/// system browser from a button or a menu row.
#[must_use]
pub fn is_web_url(url: &str) -> bool {
    url::Url::parse(url.trim())
        .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https") && parsed.has_host())
}

/// Where a thread link written in text ends: whitespace, an angle bracket or a closing
/// parenthesis, which Markdown puts around a link and no id holds.
pub fn is_thread_link_terminator(ch: char) -> bool {
    ch.is_whitespace() || matches!(ch, '<' | '>' | ')' | '"' | '\'')
}

/// Whether links copied from this process carry a development scheme
/// ([`copy_development_links`]).
static COPIES_DEVELOPMENT_LINKS: AtomicBool = AtomicBool::new(false);

/// Makes [`copied_thread_link`] and [`copied_link`] write `conn-dev://` and `orbit-dev://`, for a
/// bundle that answers those schemes and not the production ones. The app decides once, at launch.
pub fn copy_development_links() {
    COPIES_DEVELOPMENT_LINKS.store(true, Ordering::Relaxed);
}

/// The `conn://thread/<environmentId>/<threadId>` link for a thread, for links that other
/// machines and builds read. The ids go in as written, as the Conn Server writes them in its own
/// links. The older `orbit://thread/…` form still parses.
#[must_use]
pub fn format_thread_link(environment_id: &str, thread_id: &str) -> String {
    thread_link_in("conn", environment_id, thread_id)
}

/// What "Copy thread link" writes: [`format_thread_link`], or its `conn-dev://` form in a
/// development build ([`copy_development_links`]), so opening the link leads back to this app.
#[must_use]
pub fn copied_thread_link(environment_id: &str, thread_id: &str) -> String {
    let development = COPIES_DEVELOPMENT_LINKS.load(Ordering::Relaxed);
    thread_link_in(own_scheme(false, development), environment_id, thread_id)
}

/// What "Copy Link" writes for a link in a message: a thread in Conn's own scheme, a document or a
/// task in Orbit's, each in its development form in a development build. The rest of the link, and
/// any other link, a document's Hub URL included, stays as written.
#[must_use]
pub fn copied_link(link: &str) -> String {
    copied_link_in(link, COPIES_DEVELOPMENT_LINKS.load(Ordering::Relaxed))
}

fn copied_link_in(link: &str, development: bool) -> String {
    if !is_conn_scheme(link) {
        return link.to_owned();
    }
    let orbit_object = match parse_deep_link(link) {
        Some(DeepLink::Document(_) | DeepLink::Task(_)) => true,
        Some(DeepLink::Thread { .. }) => false,
        _ => return link.to_owned(),
    };
    link.trim().split_once("://").map_or_else(
        || link.to_owned(),
        |(_, rest)| format!("{}://{rest}", own_scheme(orbit_object, development)),
    )
}

/// The scheme links are written in: Orbit's for the Hub's objects, Conn's for threads.
const fn own_scheme(orbit_object: bool, development: bool) -> &'static str {
    match (orbit_object, development) {
        (true, true) => "orbit-dev",
        (true, false) => "orbit",
        (false, true) => "conn-dev",
        (false, false) => "conn",
    }
}

fn thread_link_in(scheme: &str, environment_id: &str, thread_id: &str) -> String {
    format!("{scheme}://thread/{environment_id}/{thread_id}")
}

/// The query keys a `conn://thread/…` deep link names its environment by.
const ENVIRONMENT_QUERY_KEYS: [&str; 4] = ["environmentId", "environment", "node", "instance"];

/// Reads a whole string as a thread link of any scheme, or `None`. The ids are taken as
/// written: a thread id can hold a percent escape of its own. A query or fragment is ignored,
/// and a `conn://thread/<id>` link with one segment is a deep link (see [`parse_deep_link`]),
/// not a thread link. So is a `conn://thread/…` link whose query names the environment
/// (`?environmentId=<id>`): its whole path is the thread id, as it always was.
#[must_use]
pub fn parse_thread_link(raw: &str) -> Option<ThreadLink> {
    read_thread_link(raw, is_thread_link_terminator)
}

/// [`parse_thread_link`] with `ends` naming the characters no id may hold. Prose needs every
/// [`is_thread_link_terminator`]; a link that is already whole, such as a Markdown destination,
/// only rules out whitespace, so an id may hold `)` or a quote.
fn read_thread_link(raw: &str, ends: fn(char) -> bool) -> Option<ThreadLink> {
    let raw = raw.trim();
    let prefix = thread_link_prefix(raw)?;
    let rest = &raw[prefix.len()..];
    if rest.chars().any(ends) {
        return None;
    }
    if url::Url::parse(raw)
        .is_ok_and(|parsed| query_param(&parsed, &ENVIRONMENT_QUERY_KEYS).is_some())
    {
        return None;
    }
    let rest = rest.split(['?', '#']).next().unwrap_or_default();
    let (environment_id, thread_id) = rest.split_once('/')?;
    let thread_id = thread_id.trim_end_matches('/');
    if environment_id.is_empty() || thread_id.is_empty() || thread_id.contains('/') {
        return None;
    }
    Some(ThreadLink {
        environment_id: Some(environment_id.to_owned()),
        thread_id: thread_id.to_owned(),
    })
}

/// Parses a `conn://`, `conn-dev://`, `orbit://` or `orbit-dev://` URL, an Orbit document link ([`parse_document_link`]), or a thread link
/// ([`parse_thread_link`], whose ids may here hold `)` or a quote, as the Conn Server writes
/// them: taken as written, never decoded).
///
/// Returns `None` for non-Conn URLs, malformed percent-encoding, or unrelated routes (such as
/// sign-in callbacks like `conn://app/welcome`).
#[must_use]
pub fn parse_deep_link(raw: &str) -> Option<DeepLink> {
    if let Some(link) = parse_document_link(raw) {
        return Some(DeepLink::Document(link));
    }
    if let Some(link) = read_thread_link(raw, char::is_whitespace) {
        return Some(DeepLink::Thread {
            thread_id: link.thread_id,
            environment_id: link.environment_id,
        });
    }
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if !LINK_SCHEMES.contains(&parsed.scheme()) {
        return None;
    }
    let host = parsed.host_str()?;
    match host {
        "workspace" => {
            let trimmed = parsed.path().trim_matches('/');
            if trimmed.is_empty() {
                return Some(DeepLink::Workspace("all".to_owned()));
            }
            let decoded = percent_decode_utf8(trimmed)?;
            let name = decoded.trim();
            if name.is_empty() {
                Some(DeepLink::Workspace("all".to_owned()))
            } else {
                Some(DeepLink::Workspace(name.to_owned()))
            }
        }
        "thread" => {
            let trimmed = parsed.path().trim_matches('/');
            if trimmed.is_empty() {
                return None;
            }
            let thread_id = percent_decode_utf8(trimmed)?;
            let thread_id = thread_id.trim();
            if thread_id.is_empty() {
                return None;
            }
            let env = query_param(&parsed, &ENVIRONMENT_QUERY_KEYS);
            Some(DeepLink::Thread {
                thread_id: thread_id.to_owned(),
                environment_id: env,
            })
        }
        "open-thread" => {
            let thread_id = query_param(&parsed, &["threadId", "thread", "id"])?;
            let env = query_param(&parsed, &ENVIRONMENT_QUERY_KEYS);
            Some(DeepLink::Thread {
                thread_id,
                environment_id: env,
            })
        }
        "task" => {
            let id = parsed.path().strip_prefix('/')?;
            let id = id.strip_suffix('/').unwrap_or(id);
            let digits = !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit());
            (digits && !id.starts_with('0'))
                .then(|| id.parse().ok())
                .flatten()
                .map(DeepLink::Task)
        }
        "open-workspace" | "workspace-root" => {
            let path = query_param(&parsed, &["workspaceRoot", "path"])?;
            Some(DeepLink::WorkspaceRoot(path))
        }
        _ => None,
    }
}

fn query_param(parsed: &url::Url, keys: &[&str]) -> Option<String> {
    for (k, v) in parsed.query_pairs() {
        if keys.iter().any(|candidate| *candidate == k.as_ref()) {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Strict UTF-8 percent-decoder (rejects invalid `%XX` escapes like `decodeURIComponent`).
fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Lowercased alphanumeric folding matching Conn's `workspaceNameKey` in `workspaceLink.ts`.
#[must_use]
pub fn workspace_name_key(name: &str) -> String {
    name.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .collect()
}

/// Whether `token` selects all projects (`""`, `"all"`, `"allprojects"`, `"none"`).
#[must_use]
pub fn means_all_projects(token: &str) -> bool {
    matches!(
        workspace_name_key(token).as_str(),
        "" | "all" | "allprojects" | "none"
    )
}

/// Resolves a workspace token (id, name, or unique prefix like `"DLF"` -> `"DLF - Leden"`)
/// against `(id, name)` pairs.
///
/// - Returns `Some(None)` when `token` means all projects.
/// - Returns `Some(Some((id, name)))` when one workspace matches unambiguously.
/// - Returns `None` when no workspace matches or a prefix is ambiguous across multiple workspaces.
#[must_use]
pub fn match_workspace(
    token: &str,
    workspaces: &[(String, String)],
) -> Option<Option<(String, String)>> {
    if means_all_projects(token) {
        return Some(None);
    }
    // 1. Exact id match
    if let Some((id, name)) = workspaces.iter().find(|(id, _)| id == token) {
        return Some(Some((id.clone(), name.clone())));
    }
    // 2. Exact folded name match
    let key = workspace_name_key(token);
    if key.is_empty() {
        return None;
    }
    if let Some((id, name)) = workspaces
        .iter()
        .find(|(_, name)| workspace_name_key(name) == key)
    {
        return Some(Some((id.clone(), name.clone())));
    }
    // 3. Unique folded prefix match
    let matches: Vec<&(String, String)> = workspaces
        .iter()
        .filter(|(_, name)| {
            let candidate = workspace_name_key(name);
            candidate.starts_with(&key) && candidate != key
        })
        .collect();
    if matches.is_empty() {
        return None;
    }
    let unique_keys: HashSet<String> = matches
        .iter()
        .map(|(_, name)| workspace_name_key(name))
        .collect();
    if unique_keys.len() == 1 {
        let (id, name) = matches[0];
        Some(Some((id.clone(), name.clone())))
    } else {
        None
    }
}

/// Resolved Unix socket address & directory matching Conn's `resolveDesktopAppControlAddress`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlSocketAddress {
    pub address: PathBuf,
    pub directory: PathBuf,
}

/// First 12 bytes of SHA-256 as 24 lowercase hex chars (exact match to Conn's `shortHash`).
#[must_use]
pub fn short_state_hash(state_dir: &str) -> String {
    let digest = Sha256::digest(state_dir.as_bytes());
    let mut out = String::with_capacity(24);
    for byte in &digest[..12] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Resolves the Unix domain control socket path for `state_dir` matching
/// `packages/shared/src/desktopAppControl.ts`.
#[must_use]
pub fn resolve_control_socket_address(
    state_dir: &Path,
    temp_dir: &Path,
    user_id: Option<u32>,
) -> ControlSocketAddress {
    let state_str = state_dir.to_string_lossy();
    let state_hash = short_state_hash(&state_str);
    let user_key = match user_id {
        Some(uid) => uid.to_string(),
        None => state_hash[..12].to_owned(),
    };
    let socket_name = format!("{state_hash}.sock");
    // Conn's own directory: a Commander from before the rename serves its socket elsewhere, so
    // neither app replaces the other's.
    let mut directory = temp_dir.join(format!("conn-{user_key}"));
    let candidate = directory.join(&socket_name);
    if candidate.to_string_lossy().len() > MAX_MACOS_UNIX_PATH_BYTES {
        directory = PathBuf::from("/tmp").join(format!("conn-{user_key}"));
    }
    let address = directory.join(socket_name);
    ControlSocketAddress { address, directory }
}

/// One request sent over the desktop app control socket (`DesktopAppActivationRequest`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ControlRequest {
    #[serde(rename = "open-workspace", rename_all = "camelCase")]
    OpenWorkspace {
        version: u8,
        request_id: String,
        workspace_root: String,
        platform: String,
    },
    #[serde(rename = "open-thread", rename_all = "camelCase")]
    OpenThread {
        version: u8,
        request_id: String,
        environment_id: String,
        thread_id: String,
    },
    #[serde(rename = "select-workspace", rename_all = "camelCase")]
    SelectWorkspace {
        version: u8,
        request_id: String,
        workspace: String,
    },
}

impl ControlRequest {
    #[must_use]
    pub fn version(&self) -> u8 {
        match self {
            Self::OpenWorkspace { version, .. }
            | Self::OpenThread { version, .. }
            | Self::SelectWorkspace { version, .. } => *version,
        }
    }

    #[must_use]
    pub fn request_id(&self) -> &str {
        match self {
            Self::OpenWorkspace { request_id, .. }
            | Self::OpenThread { request_id, .. }
            | Self::SelectWorkspace { request_id, .. } => request_id,
        }
    }
}

/// One response written back over the control socket (`DesktopAppActivationResponse`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ControlResponse {
    #[serde(rename_all = "camelCase")]
    ThreadSuccess {
        version: u8,
        request_id: String,
        ok: bool,
        project_id: String,
        thread_id: String,
    },
    #[serde(rename_all = "camelCase")]
    WorkspaceSuccess {
        version: u8,
        request_id: String,
        ok: bool,
        workspace_id: Option<String>,
        workspace_name: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Failure {
        version: u8,
        request_id: String,
        ok: bool,
        code: String,
        message: String,
    },
}

impl ControlResponse {
    #[must_use]
    pub fn thread_ok(
        request_id: impl Into<String>,
        project_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self::ThreadSuccess {
            version: DESKTOP_APP_ACTIVATION_PROTOCOL_VERSION,
            request_id: request_id.into(),
            ok: true,
            project_id: project_id.into(),
            thread_id: thread_id.into(),
        }
    }

    #[must_use]
    pub fn workspace_ok(
        request_id: impl Into<String>,
        workspace_id: Option<String>,
        workspace_name: Option<String>,
    ) -> Self {
        Self::WorkspaceSuccess {
            version: DESKTOP_APP_ACTIVATION_PROTOCOL_VERSION,
            request_id: request_id.into(),
            ok: true,
            workspace_id,
            workspace_name,
        }
    }

    #[must_use]
    pub fn failure(
        request_id: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self::Failure {
            version: DESKTOP_APP_ACTIVATION_PROTOCOL_VERSION,
            request_id: request_id.into(),
            ok: false,
            code: code.into(),
            message: message.into(),
        }
    }
}

/// One incoming control socket request paired with its reply channel.
pub type IncomingControlRequest = (ControlRequest, oneshot::Sender<ControlResponse>);

/// Live control socket server handle; dropping aborts the listener and cleans up our socket.
#[derive(Debug)]
pub struct ControlServerHandle {
    address: PathBuf,
    inode: Option<u64>,
    task: tokio::task::JoinHandle<()>,
}

impl ControlServerHandle {
    #[must_use]
    pub fn address(&self) -> &Path {
        &self.address
    }
}

impl Drop for ControlServerHandle {
    fn drop(&mut self) {
        self.task.abort();
        #[cfg(unix)]
        if let Some(expected_ino) = self.inode
            && let Ok(meta) = std::fs::symlink_metadata(&self.address)
        {
            use std::os::unix::fs::MetadataExt as _;
            if meta.ino() == expected_ino {
                let _ = std::fs::remove_file(&self.address);
            }
        }
    }
}

/// Starts Conn's Unix domain control socket server on the active Tokio runtime.
///
/// # Errors
///
/// Returns an `std::io::Error` if the socket directory cannot be created or bound.
#[cfg(unix)]
pub fn start_control_server(
    socket: &ControlSocketAddress,
    tx: mpsc::UnboundedSender<IncomingControlRequest>,
) -> std::io::Result<ControlServerHandle> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    use tokio::net::UnixListener;

    std::fs::create_dir_all(&socket.directory)?;
    let dir_meta = std::fs::symlink_metadata(&socket.directory)?;
    if !dir_meta.is_dir() || dir_meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{} is not a directory", socket.directory.display()),
        ));
    }
    std::fs::set_permissions(&socket.directory, std::fs::Permissions::from_mode(0o700))?;

    static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = socket
        .directory
        .join(format!("{}-{seq}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&staging);

    let listener = UnixListener::bind(&staging)?;
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o600))?;
    let inode = std::fs::symlink_metadata(&staging).ok().map(|m| m.ino());
    if let Err(err) = std::fs::rename(&staging, &socket.address) {
        let _ = std::fs::remove_file(&staging);
        return Err(err);
    }

    let task = tokio::spawn(async move {
        while let Ok((stream, _addr)) = listener.accept().await {
            let tx = tx.clone();
            tokio::spawn(async move {
                handle_connection(stream, tx).await;
            });
        }
    });

    Ok(ControlServerHandle {
        address: socket.address.clone(),
        inode,
        task,
    })
}

#[cfg(unix)]
async fn handle_connection(
    stream: tokio::net::UnixStream,
    tx: mpsc::UnboundedSender<IncomingControlRequest>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = Vec::new();
    let read_result = tokio::time::timeout(SOCKET_READ_TIMEOUT, async {
        loop {
            let n = reader.read_until(b'\n', &mut line).await?;
            if line.len() > MAX_REQUEST_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "too-large",
                ));
            }
            if n == 0 || line.ends_with(b"\n") {
                return Ok(());
            }
        }
    })
    .await;

    let response = match read_result {
        Err(_) => return,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::InvalidData => ControlResponse::failure(
            "invalid-request",
            "invalid-request",
            "The desktop app request is too large.",
        ),
        Ok(Err(_)) => return,
        Ok(Ok(())) => {
            if line.is_empty() {
                return;
            }
            let text = String::from_utf8_lossy(&line);
            let trimmed = text.trim();
            match serde_json::from_str::<serde_json::Value>(trimmed) {
                Err(_) => ControlResponse::failure(
                    "invalid-request",
                    "invalid-request",
                    "The desktop app request is not valid JSON.",
                ),
                Ok(raw) => {
                    let fallback_id = raw
                        .get("requestId")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("invalid-request")
                        .to_owned();
                    match serde_json::from_value::<ControlRequest>(raw) {
                        Err(_) => ControlResponse::failure(
                            fallback_id,
                            "invalid-request",
                            "The desktop app request is invalid.",
                        ),
                        Ok(req)
                            if req.version() != DESKTOP_APP_ACTIVATION_PROTOCOL_VERSION
                                || req.request_id().trim().is_empty() =>
                        {
                            ControlResponse::failure(
                                fallback_id,
                                "invalid-request",
                                "The desktop app request is invalid.",
                            )
                        }
                        Ok(req) => {
                            let req_id = req.request_id().to_owned();
                            let (reply_tx, reply_rx) = oneshot::channel();
                            if tx.send((req, reply_tx)).is_err() {
                                ControlResponse::failure(
                                    req_id,
                                    "renderer-unavailable",
                                    "Conn is shutting down.",
                                )
                            } else {
                                match tokio::time::timeout(REQUEST_HANDLE_TIMEOUT, reply_rx).await {
                                    Ok(Ok(reply)) => reply,
                                    Ok(Err(_)) => ControlResponse::failure(
                                        req_id,
                                        "renderer-unavailable",
                                        "Conn closed before answering the request.",
                                    ),
                                    Err(_) => ControlResponse::failure(
                                        req_id,
                                        "request-timeout",
                                        "The desktop app did not finish opening in time.",
                                    ),
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    if let Ok(mut encoded) = serde_json::to_string(&response) {
        encoded.push('\n');
        let _ = write_half.write_all(encoded.as_bytes()).await;
        let _ = write_half.shutdown().await;
    }
}

#[expect(
    clippy::panic_in_result_fn,
    reason = "tests assert expected control socket responses and use ? for setup"
)]
#[cfg(test)]
mod tests {
    use super::*;

    fn doc(project: &str, entry: u64) -> Option<DocumentLink> {
        Some(DocumentLink {
            project: project.to_owned(),
            entry,
        })
    }

    #[test]
    fn parses_document_links_in_all_four_schemes() {
        for raw in [
            "conn://document/orbit/341",
            "conn-dev://document/orbit/341",
            "orbit://document/orbit/341",
            "orbit-dev://document/orbit/341",
            "  conn://document/orbit/341/  ",
            "CONN://Document/orbit/341",
            "conn://document/orbit/341?version=2",
            "conn://document/orbit/341#L10-L20",
        ] {
            assert_eq!(parse_document_link(raw), doc("orbit", 341), "{raw}");
            assert_eq!(
                parse_deep_link(raw),
                Some(DeepLink::Document(DocumentLink {
                    project: "orbit".to_owned(),
                    entry: 341
                })),
                "{raw}"
            );
        }
        assert_eq!(parse_document_link("conn://document/42/7"), doc("42", 7));
        assert_eq!(
            parse_document_link("orbit://document/my_proj-2/18446744073709551615"),
            doc("my_proj-2", u64::MAX)
        );
    }

    #[test]
    fn document_links_never_take_the_apps_own_labels_or_other_routes() {
        for raw in [
            "conn://document-start",
            "conn://document-start/orbit/341",
            "conn://documents/orbit/341",
            "conn://annotations",
            "conn://annotations/orbit/341",
            "conn://document",
            "conn://document/",
            "conn://document/orbit",
            "conn://document/orbit/",
            "conn://document/orbit/0",
            "conn://document/orbit/01",
            "conn://document/orbit/-1",
            "conn://document/orbit/abc",
            "conn://document/orbit/341/extra",
            "conn://document//341",
            "conn://document/or.bit/341",
            "conn://document/%2e%2e/341",
            "conn://document/orbit/99999999999999999999999",
            "conn://document/orbit/341)",
            "conn://document/orbit/3 41",
            "see conn://document/orbit/341",
            "https://document/orbit/341",
            "https://hub.orbit/api/v1/projects/orbit/documents/341/download",
            "https://hub.orbit/api/v1/projects/orbit/documents/0/content",
            "https://hub.orbit/api/v1/projects/or.bit/documents/341/content",
            "https://hub.example/api/v1/projects/orbit/documents/341/content",
            "orbit://task/42",
        ] {
            assert_eq!(parse_document_link(raw), None, "{raw}");
            assert!(
                !matches!(parse_deep_link(raw), Some(DeepLink::Document(_))),
                "{raw}"
            );
        }
        assert_eq!(
            parse_document_link(&format!("conn://document/{}/1", "a".repeat(64))),
            None
        );
        // The labels stay what they were: not deep links at all.
        assert_eq!(parse_deep_link("conn://document-start"), None);
        assert_eq!(parse_deep_link("conn://annotations"), None);
        // Thread links still read as threads.
        assert!(matches!(
            parse_deep_link("conn://thread/env-1/thr-9"),
            Some(DeepLink::Thread { .. })
        ));
    }

    #[test]
    fn a_stored_hub_document_url_opens_the_document_and_copies_as_written() {
        let url = "https://hub.orbit/api/v1/projects/orbit/documents/341/content";
        assert_eq!(parse_document_link(url), doc("orbit", 341));
        assert!(matches!(parse_deep_link(url), Some(DeepLink::Document(_))));
        assert!(starts_document_link(url));
        for development in [false, true] {
            assert_eq!(copied_link_in(url, development), url);
        }
        assert!(!starts_document_link("https://hub.orbit/api/v1/nodes"));

        // The Hub's former name is an ordinary web address.
        let former = url.replace(
            conn_orbit::DEFAULT_ORBIT_HUB_URL,
            conn_orbit::LEGACY_ORBIT_HUB_URL,
        );
        assert_ne!(former, url);
        assert_eq!(parse_document_link(&former), None);
        assert_eq!(parse_deep_link(&former), None);
        assert!(!starts_document_link(&former));
    }

    #[test]
    fn finds_where_a_document_link_starts() {
        assert!(starts_document_link("conn://document/orbit/1 and more"));
        assert!(starts_document_link("Orbit-Dev://DOCUMENT/x/1"));
        assert!(starts_document_link("conn-dev://document/"));
        assert!(!starts_document_link("conn://document-start"));
        assert!(!starts_document_link("conn://thread/e/t"));
        assert!(!starts_document_link("xconn://document/a/1"));
        assert!(!starts_document_link("conn://doc"));
    }

    #[test]
    fn parses_conn_deep_links() {
        assert_eq!(
            parse_deep_link("conn://workspace/orbit"),
            Some(DeepLink::Workspace("orbit".to_owned()))
        );
        assert_eq!(
            parse_deep_link("orbit://workspace/Desktop%20apps/"),
            Some(DeepLink::Workspace("Desktop apps".to_owned()))
        );
        assert_eq!(
            parse_deep_link("conn-dev://workspace/"),
            Some(DeepLink::Workspace("all".to_owned()))
        );
        assert_eq!(
            parse_deep_link("conn://thread/thr-123?environmentId=node-1"),
            Some(DeepLink::Thread {
                thread_id: "thr-123".to_owned(),
                environment_id: Some("node-1".to_owned()),
            })
        );
        assert_eq!(
            parse_deep_link("conn://open-thread?threadId=thr-9&node=nick"),
            Some(DeepLink::Thread {
                thread_id: "thr-9".to_owned(),
                environment_id: Some("nick".to_owned()),
            })
        );
        assert_eq!(parse_deep_link("https://workspace/orbit"), None);
        assert_eq!(parse_deep_link("conn://workspace/%E0%A4%A"), None);
        assert_eq!(parse_deep_link("conn://app/welcome"), None);
    }

    fn link(environment_id: Option<&str>, thread_id: &str) -> Option<ThreadLink> {
        Some(ThreadLink {
            environment_id: environment_id.map(str::to_owned),
            thread_id: thread_id.to_owned(),
        })
    }

    #[test]
    fn parses_the_conn_thread_link() {
        assert_eq!(
            parse_thread_link("conn://thread/env-1/thr-9"),
            link(Some("env-1"), "thr-9")
        );
        assert_eq!(
            parse_thread_link("  conn://thread/env-1/thr-9/  "),
            link(Some("env-1"), "thr-9")
        );
        assert_eq!(
            parse_thread_link("conn://thread/env-1/thr-9?x=1#top"),
            link(Some("env-1"), "thr-9")
        );
        assert_eq!(
            parse_thread_link("CONN://thread/env-1/thr-9"),
            link(Some("env-1"), "thr-9")
        );
    }

    #[test]
    fn links_of_other_schemes_are_not_conn_links() {
        for raw in [
            "conn-thread://v2/env-1/thr-9",
            "other://thread/env-1/thr-9",
            "other-dev://workspace/orbit",
        ] {
            assert_eq!(parse_thread_link(raw), None, "{raw}");
            assert_eq!(parse_deep_link(raw), None, "{raw}");
            assert!(!is_conn_scheme(raw), "{raw}");
            assert_eq!(find_thread_link(raw, 0), None, "{raw}");
        }
    }

    #[test]
    fn thread_link_ids_are_taken_as_written() {
        assert_eq!(
            parse_thread_link("conn://thread/env-1/a%2Fb%41"),
            link(Some("env-1"), "a%2Fb%41")
        );
    }

    #[test]
    fn rejects_what_is_not_a_whole_thread_link() {
        for raw in [
            "conn://thread/thr-9",
            "conn://thread//thr-9",
            "conn://thread/env-1/",
            "conn://thread/env-1/a/b",
            "conn://thread/",
            "conn://workspace/env-1/thr-9",
            "https://example.com/thread/env-1/thr-9",
            "see conn://thread/env-1/thr-9",
            "conn://thread/env-1/thr-9)",
            "é",
            "",
        ] {
            assert_eq!(parse_thread_link(raw), None, "{raw}");
        }
    }

    #[test]
    fn formats_the_conn_thread_link_and_reads_it_back() {
        let text = format_thread_link("env-1", "thr-9");
        assert_eq!(text, "conn://thread/env-1/thr-9");
        assert_eq!(copied_thread_link("env-1", "thr-9"), text);
        let development = thread_link_in("conn-dev", "env-1", "thr-9");
        assert_eq!(development, "conn-dev://thread/env-1/thr-9");
        for text in [text, development] {
            assert_eq!(parse_thread_link(&text), link(Some("env-1"), "thr-9"));
        }
    }

    #[test]
    fn deep_links_accept_the_older_orbit_thread_link() {
        let expected = thread(Some("env-1"), "thr-9");
        assert_eq!(parse_deep_link("conn://thread/env-1/thr-9"), expected);
        assert_eq!(parse_deep_link("orbit://thread/env-1/thr-9"), expected);
    }

    #[test]
    fn reads_a_task_link_in_every_scheme() {
        for raw in [
            "orbit://task/42",
            "orbit-dev://task/42/",
            "conn://task/42?tab=brief",
            "ORBIT://task/42",
        ] {
            assert_eq!(parse_deep_link(raw), Some(DeepLink::Task(42)), "{raw}");
        }
        for raw in [
            "orbit://task",
            "orbit://task/",
            "orbit://task/0",
            "orbit://task/042",
            "orbit://task/-4",
            "orbit://task/42/agents",
            "orbit://task/abc",
            "orbit://task/99999999999999999999",
            "https://task/42",
        ] {
            assert_eq!(parse_deep_link(raw), None, "{raw}");
        }
    }

    #[test]
    fn copied_links_carry_the_scheme_of_what_they_name() {
        for (link, production, development) in [
            (
                "orbit://thread/env-1/thr-9",
                "conn://thread/env-1/thr-9",
                "conn-dev://thread/env-1/thr-9",
            ),
            (
                "conn://document/orbit/341?version=2#L10",
                "orbit://document/orbit/341?version=2#L10",
                "orbit-dev://document/orbit/341?version=2#L10",
            ),
            (
                "conn-dev://task/42",
                "orbit://task/42",
                "orbit-dev://task/42",
            ),
            (
                "conn://workspace/x",
                "conn://workspace/x",
                "conn://workspace/x",
            ),
            ("https://a.test/x", "https://a.test/x", "https://a.test/x"),
        ] {
            assert_eq!(copied_link_in(link, false), production);
            assert_eq!(copied_link_in(link, true), development);
        }
    }

    fn thread(environment_id: Option<&str>, thread_id: &str) -> Option<DeepLink> {
        Some(DeepLink::Thread {
            thread_id: thread_id.to_owned(),
            environment_id: environment_id.map(str::to_owned),
        })
    }

    #[test]
    fn deep_links_take_a_thread_link_id_with_a_parenthesis_as_written() {
        // The Conn Server writes ids verbatim (`conn-mcp` `links.rs`), in `<…>` when they hold a
        // parenthesis; Markdown hands the link on without the brackets.
        assert_eq!(
            parse_deep_link("conn://thread/env-1/thr(1)"),
            thread(Some("env-1"), "thr(1)")
        );
        assert_eq!(
            parse_deep_link("conn://thread/env-1/thread%2F(1)"),
            thread(Some("env-1"), "thread%2F(1)")
        );
        assert_eq!(
            parse_deep_link("conn://thread/env:one/it's\"x\"?a=1"),
            thread(Some("env:one"), "it's\"x\"")
        );
        // Prose still ends a link at the parenthesis.
        assert_eq!(parse_thread_link("conn://thread/env-1/thr(1)"), None);
    }

    #[test]
    fn deep_links_keep_reading_older_thread_paths() {
        assert_eq!(
            parse_deep_link("conn://thread/thr-9"),
            thread(None, "thr-9")
        );
        assert_eq!(
            parse_deep_link("conn://thread/org/team/task?environmentId=env"),
            thread(Some("env"), "org/team/task")
        );
        assert_eq!(
            parse_deep_link("orbit://thread/a%20b?node=nick"),
            thread(Some("nick"), "a b")
        );
    }

    #[test]
    fn an_environment_in_the_query_makes_the_whole_path_the_thread_id() {
        for (raw, thread_id) in [
            ("conn://thread/team/task?environmentId=env", "team/task"),
            (
                "conn://thread/team/task(1)?environmentId=env",
                "team/task(1)",
            ),
            ("conn-dev://thread/team/task?environment=env", "team/task"),
            ("CONN://thread/team/task?node=env", "team/task"),
            ("conn://thread/team/task?x=1&instance=env#top", "team/task"),
        ] {
            assert_eq!(parse_thread_link(raw), None, "{raw}");
            assert_eq!(
                parse_deep_link(raw),
                thread(Some("env"), thread_id),
                "{raw}"
            );
        }
        // Another key, or an empty environment, leaves the two segments as they are.
        assert_eq!(
            parse_thread_link("conn://thread/team/task?x=env"),
            link(Some("team"), "task")
        );
        assert_eq!(
            parse_deep_link("conn://thread/team/task?environmentId="),
            thread(Some("team"), "task")
        );
    }

    #[test]
    fn reads_orbit_thread_and_deep_links_like_conn_ones() {
        for scheme in ["orbit", "orbit-dev", "Orbit", "ORBIT-DEV"] {
            assert_eq!(
                parse_thread_link(&format!("{scheme}://thread/env-1/thr-9")),
                link(Some("env-1"), "thr-9"),
                "{scheme}"
            );
            assert_eq!(
                parse_deep_link(&format!("{scheme}://thread/env-1/thr-9")),
                thread(Some("env-1"), "thr-9"),
                "{scheme}"
            );
            assert_eq!(
                parse_deep_link(&format!("{scheme}://thread/team/task?environmentId=env")),
                thread(Some("env"), "team/task"),
                "{scheme}"
            );
            assert_eq!(
                parse_deep_link(&format!("{scheme}://thread/thr-9")),
                thread(None, "thr-9"),
                "{scheme}"
            );
            assert_eq!(
                parse_deep_link(&format!("{scheme}://open-thread?threadId=thr-9&node=nick")),
                thread(Some("nick"), "thr-9"),
                "{scheme}"
            );
            assert_eq!(
                parse_deep_link(&format!("{scheme}://workspace/orbit")),
                Some(DeepLink::Workspace("orbit".to_owned())),
                "{scheme}"
            );
            assert_eq!(
                parse_deep_link(&format!("{scheme}://open-workspace?path=/srv/x")),
                Some(DeepLink::WorkspaceRoot("/srv/x".to_owned())),
                "{scheme}"
            );
        }
        // Prose rules hold for the new schemes too.
        assert_eq!(parse_thread_link("orbit://thread/env-1/thr(1)"), None);
        assert_eq!(parse_thread_link("orbit://thread/env-1/a/b"), None);
        assert_eq!(parse_thread_link("orbitx://thread/env-1/thr-9"), None);
        assert_eq!(parse_thread_link("xorbit://thread/env-1/thr-9"), None);
        // A route no parser knows is no deep link, but stays an in-app scheme: it never goes to
        // the system.
        for raw in [
            "orbit://tasks/42",
            "orbit-dev://app/welcome",
            "ORBIT://nothing",
        ] {
            assert_eq!(parse_deep_link(raw), None, "{raw}");
            assert!(is_conn_scheme(raw), "{raw}");
        }
    }

    #[test]
    fn finds_where_a_thread_link_starts_in_any_case() {
        for text in [
            "conn://thread/e/t",
            "conn-dev://thread/e/t",
            "orbit://thread/e/t",
            "orbit-dev://thread/e/t",
            "ORBIT://Thread/e/t",
        ] {
            assert!(starts_thread_link(text), "{text}");
        }
        for text in [
            "orbit://document/x/1",
            "orbit://threads/e/t",
            "xorbit",
            "conn://thread",
            "",
        ] {
            assert!(!starts_thread_link(text), "{text}");
        }
        let text = "See Orbit-Dev://thread/e/t or conn://thread/e/u";
        assert_eq!(find_thread_link(text, 0), Some(4));
        assert_eq!(
            find_thread_link(text, 5),
            Some(text.find("conn://").unwrap())
        );
        assert_eq!(find_thread_link(text, text.len()), None);
        assert_eq!(find_thread_link(text, text.len() + 1), None);
        assert_eq!(find_thread_link("é orbit://thread/e/t", 0), Some(3));
        assert_eq!(find_thread_link("no link here", 0), None);
    }

    #[test]
    fn knows_every_conn_scheme_in_any_case() {
        for url in [
            "conn://thread/env-1/thr-9",
            "conn-dev://workspace/",
            "orbit://thread/env-1/thr-9",
            "orbit-dev://workspace/",
            "Orbit://x",
            "ORBIT-DEV://x",
            "CONN://thread/x",
            "Conn-Dev://x",
            "  conn://app/welcome",
            "conn:opaque",
            "conn://",
        ] {
            assert!(is_conn_scheme(url), "{url}");
        }
        for url in [
            "https://conn.example.com",
            "http://localhost:3000/conn://thread/e/t",
            "mailto:conn@example.com",
            "connx://thread/e/t",
            "xconn://thread/e/t",
            "orbitx://thread/e/t",
            "xorbit://thread/e/t",
            "conn",
            "conn/thread/e/t",
            "",
        ] {
            assert!(!is_conn_scheme(url), "{url}");
        }
    }

    #[test]
    fn only_absolute_http_addresses_are_web_urls() {
        for url in [
            "https://a.test/x",
            "HTTP://localhost:1455/cb",
            " https://a.test ",
        ] {
            assert!(is_web_url(url), "{url}");
        }
        for url in [
            "conn://thread/env-1/thr-9",
            "conn-dev://workspace/",
            "orbit://thread/env-1/thr-9",
            "mailto:me@a.test",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "vscode://open",
            "//a.test/x",
            "/relative",
            "",
        ] {
            assert!(!is_web_url(url), "{url}");
        }
    }

    #[test]
    fn matches_workspaces_by_exact_folded_and_unique_prefix() {
        let list = vec![
            ("ws-1".to_owned(), "DLF - Leden".to_owned()),
            ("ws-2".to_owned(), "Orbit".to_owned()),
            ("ws-3".to_owned(), "App Alpha".to_owned()),
            ("ws-4".to_owned(), "App Beta".to_owned()),
        ];

        assert_eq!(match_workspace("all", &list), Some(None));
        assert_eq!(match_workspace("", &list), Some(None));
        assert_eq!(
            match_workspace("ws-2", &list),
            Some(Some(("ws-2".to_owned(), "Orbit".to_owned())))
        );
        assert_eq!(
            match_workspace("DLF", &list),
            Some(Some(("ws-1".to_owned(), "DLF - Leden".to_owned())))
        );
        // Ambiguous prefix matches two distinct workspaces -> None.
        assert_eq!(match_workspace("App", &list), None);
        assert_eq!(match_workspace("Missing", &list), None);
    }

    #[test]
    fn resolves_control_socket_address_matching_conn_hash() {
        let addr = resolve_control_socket_address(
            Path::new("/Users/nick/.conn/userdata"),
            Path::new("/tmp"),
            Some(501),
        );
        assert_eq!(addr.directory, PathBuf::from("/tmp/conn-501"));
        let name = addr.address.file_name().and_then(|s| s.to_str()).unwrap();
        assert!(name.ends_with(".sock"));
        assert_eq!(name.len(), 24 + 5);

        let long_tmp = PathBuf::from(format!("/{}", "a".repeat(95)));
        let fallback = resolve_control_socket_address(
            Path::new("/Users/nick/.conn/userdata"),
            &long_tmp,
            Some(501),
        );
        assert_eq!(fallback.directory, PathBuf::from("/tmp/conn-501"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn control_socket_round_trips_select_workspace_and_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        // Bind inside `/tmp` so the socket path always stays well under macOS `SUN_LEN` (104 bytes)
        // even when `$TMPDIR` points into a long sandbox/session directory.
        let dir = tempfile::Builder::new().prefix("cgs-").tempdir_in("/tmp")?;
        let socket = ControlSocketAddress {
            address: dir.path().join("test.sock"),
            directory: dir.path().to_path_buf(),
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<IncomingControlRequest>();
        let handle = start_control_server(&socket, tx)?;

        let responder = tokio::spawn(async move {
            if let Some((req, reply_tx)) = rx.recv().await {
                match req {
                    ControlRequest::SelectWorkspace {
                        request_id,
                        workspace,
                        ..
                    } => {
                        let _ = reply_tx.send(ControlResponse::workspace_ok(
                            request_id,
                            Some("ws-1".to_owned()),
                            Some(workspace),
                        ));
                    }
                    other => {
                        let _ = reply_tx.send(ControlResponse::failure(
                            other.request_id(),
                            "invalid-request",
                            "unexpected",
                        ));
                    }
                }
            }
        });

        // 1. Valid select-workspace request
        let mut client = tokio::net::UnixStream::connect(handle.address()).await?;
        client
            .write_all(
                br#"{"version":1,"requestId":"req-1","type":"select-workspace","workspace":"Orbit"}"#,
            )
            .await?;
        client.write_all(b"\n").await?;
        let mut reader = BufReader::new(client);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await?;
        let resp: serde_json::Value = serde_json::from_str(&resp_line)?;
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["requestId"], "req-1");
        assert_eq!(resp["workspaceName"], "Orbit");

        // 2. Invalid JSON returns error response
        let mut bad_client = tokio::net::UnixStream::connect(handle.address()).await?;
        bad_client.write_all(b"not-json\n").await?;
        let mut bad_reader = BufReader::new(bad_client);
        let mut bad_line = String::new();
        bad_reader.read_line(&mut bad_line).await?;
        let bad_resp: serde_json::Value = serde_json::from_str(&bad_line)?;
        assert_eq!(bad_resp["ok"], false);
        assert_eq!(bad_resp["code"], "invalid-request");

        let _ = responder.await;
        drop(handle);
        assert!(!socket.address.exists());
        Ok(())
    }
}
