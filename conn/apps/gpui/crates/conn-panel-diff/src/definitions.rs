//! Cmd-hover and Cmd-click definitions on a revision-bound pull request diff.
//!
//! A pull request diff has no checkout of its own: it is read from the provider at an exact
//! `(baseSha, headSha)` pair. A definition can only come from a thread checkout on Conn Server, so
//! a lookup here:
//!
//! - maps the pointed row to its own side and line with
//!   [`ReviewLineSelection::position`], the mapping review comments use. The right (new) side
//!   reads `head_sha` and the left (old) side reads `base_sha`;
//! - refuses binary files, removed (deleted) rows, files a side does not hold, non-PHP files and
//!   rows whose text is not the text drawn;
//! - picks the one authorized candidate thread of the source's environment whose project is
//!   bound to the source's repository. No candidate, or more than one, refuses: nothing falls
//!   back to another thread, and nothing provisions a checkout or wakes an instance;
//! - asks Conn Server through [`Connection::first_source_definition`] with `expectedHeadSha` set
//!   to the side's commit and `expectedLine` set to the row's text. `conn-client` keeps the
//!   targets only when Conn Server attests that exact `HEAD` (`verifiedHeadSha`), so an older
//!   Conn Server, or a checkout at another commit, answers with no target and the lookup refuses.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use conn_client::Connection;
use conn_contract::RepositoryIdentity;
use conn_contract::ReviewDiffChangeType;
use conn_contract::source::{
    DefinitionQuery, DefinitionRequest, DefinitionTarget, SourceLines, SourceLocation,
    workspace_relative,
};
use conn_state::diff_parser::{DiffFile, DiffLine, DiffLineKind};
use conn_state::review_coordinates::{ReviewLineSelection, ReviewSide};

use crate::pull_request::PullRequestDiffSource;

/// A thread the shell may resolve definitions in, with its project's repository identity.
///
/// The caller lists only threads it is authorized to use on the source environment's Conn Server
/// connection. The panel never adds one.
#[derive(Clone, Debug, PartialEq)]
pub struct DefinitionCandidate {
    pub environment_id: String,
    pub thread_id: String,
    /// The repository identity of the thread's project. `None` binds it to no repository.
    pub repository: Option<RepositoryIdentity>,
}

impl DefinitionCandidate {
    /// True when this thread is in the source's environment and its project is bound to the
    /// source's repository (a fork counts by its origin, as the pull request's base is there).
    #[must_use]
    pub fn serves(&self, source: &PullRequestDiffSource) -> bool {
        self.environment_id == source.environment_id
            && self
                .repository
                .as_ref()
                .is_some_and(|identity| identity_names(identity, &source.host, &source.repository))
    }
}

/// `canonicalKey` is `host/owner/name`, lowercase (`conn-source-control-core`).
fn identity_names(identity: &RepositoryIdentity, host: &str, repository: &str) -> bool {
    let key = format!("{}/{}", host.trim(), repository.trim());
    let same = |candidate: &str| !candidate.is_empty() && candidate.eq_ignore_ascii_case(&key);
    same(&identity.canonical_key)
        || identity
            .origin
            .as_ref()
            .is_some_and(|origin| same(&origin.canonical_key))
}

/// Why a pointed symbol has no definition. Each case is silent: the diff shows no link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DefinitionRefusal {
    /// The file is binary.
    BinaryFile,
    /// Definitions resolve in PHP files only.
    NotNavigable,
    /// A removed row: it exists only in the base and is not navigated.
    DeletedLine,
    /// The row has no usable side or line, or the file has no path on that side.
    Unmapped,
    /// The pointer is not on an identifier, or the drawn text is not the row's text.
    NoSymbol,
    /// No authorized thread of the environment is bound to the repository.
    NoCandidate,
    /// More than one thread could answer; none is chosen.
    Ambiguous,
    /// Conn Server found nothing, or did not attest the side's exact commit.
    NoMatch,
}

impl fmt::Display for DefinitionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BinaryFile => "Binary files have no definitions.",
            Self::NotNavigable => "Definitions are available in PHP files.",
            Self::DeletedLine => "Removed lines have no definitions.",
            Self::Unmapped => "This line is not in either revision.",
            Self::NoSymbol => "No symbol here.",
            Self::NoCandidate => "No checkout of this repository is open in this environment.",
            Self::Ambiguous => "More than one checkout of this repository could answer.",
            Self::NoMatch => "No definition at this pull request revision.",
        })
    }
}

/// The only candidate that [`DefinitionCandidate::serves`] the source.
///
/// # Errors
///
/// [`DefinitionRefusal::NoCandidate`] for none and [`DefinitionRefusal::Ambiguous`] for more
/// than one thread.
pub fn select_thread<'a>(
    source: &PullRequestDiffSource,
    candidates: &'a [DefinitionCandidate],
) -> Result<&'a DefinitionCandidate, DefinitionRefusal> {
    let mut serving = candidates.iter().filter(|c| c.serves(source));
    let first = serving.next().ok_or(DefinitionRefusal::NoCandidate)?;
    // The same thread listed twice is still one thread.
    if serving.any(|other| other.thread_id != first.thread_id) {
        return Err(DefinitionRefusal::Ambiguous);
    }
    Ok(first)
}

/// An identifier under the pointer, as `conn-files` keys it: its row, its zero-based UTF-16
/// start, and its byte range in the row's text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DefinitionSymbol {
    pub side: ReviewSide,
    pub line: u32,
    pub start_utf16: u32,
    pub bytes: std::ops::Range<usize>,
}

/// `conn-files`' identifier characters.
fn is_identifier_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric() || !ch.is_ascii()
}

/// The identifier that holds byte `index` of `text`: its byte range and zero-based UTF-16
/// start column. `None` when `index` is not inside an identifier.
#[must_use]
pub fn identifier_at(text: &str, index: usize) -> Option<(std::ops::Range<usize>, u32)> {
    let (at, ch) = text.char_indices().find(|&(start, ch)| {
        let end = start + ch.len_utf8();
        index >= start && index < end
    })?;
    if !is_identifier_char(ch) {
        return None;
    }
    let start = text[..at]
        .char_indices()
        .rev()
        .take_while(|&(_, ch)| is_identifier_char(ch))
        .last()
        .map_or(at, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .find(|&(_, ch)| !is_identifier_char(ch))
        .map_or(text.len(), |(i, _)| at + i);
    let start_utf16 = text[..start].encode_utf16().count();
    Some((start..end, u32::try_from(start_utf16).ok()?))
}

/// A lookup ready to send: the chosen thread, the symbol and Conn Server's request.
#[derive(Clone, Debug)]
pub struct DefinitionProbe {
    pub thread_id: String,
    pub symbol: DefinitionSymbol,
    pub request: DefinitionRequest,
}

/// Builds the lookup for byte `index` of `drawn`, the text drawn for `line` on `side` of
/// `file`. `side` is the half the pointer is on: the right in a unified view.
///
/// # Errors
///
/// The [`DefinitionRefusal`] that applies first, in the order of its cases.
pub fn definition_probe(
    source: &PullRequestDiffSource,
    file: &DiffFile,
    line: &DiffLine,
    side: ReviewSide,
    drawn: &str,
    index: usize,
    candidates: &[DefinitionCandidate],
) -> Result<DefinitionProbe, DefinitionRefusal> {
    if source.binary || file.is_binary {
        return Err(DefinitionRefusal::BinaryFile);
    }
    if line.kind == DiffLineKind::Removed {
        return Err(DefinitionRefusal::DeletedLine);
    }
    let selection = ReviewLineSelection::of(line, Some(side));
    let position = selection
        .position()
        .map_err(|_| DefinitionRefusal::Unmapped)?;
    let (path, revision) = match position.side {
        ReviewSide::Right if source.change_type != ReviewDiffChangeType::Deleted => {
            (&source.new_path, &source.head_sha)
        }
        ReviewSide::Left if source.change_type != ReviewDiffChangeType::New => {
            (&source.old_path, &source.base_sha)
        }
        _ => return Err(DefinitionRefusal::Unmapped),
    };
    if path.is_empty() || !workspace_relative(path) {
        return Err(DefinitionRefusal::Unmapped);
    }
    if !path.ends_with(".php") {
        return Err(DefinitionRefusal::NotNavigable);
    }
    if drawn != line.text {
        return Err(DefinitionRefusal::NoSymbol);
    }
    let (bytes, start_utf16) =
        identifier_at(&line.text, index).ok_or(DefinitionRefusal::NoSymbol)?;
    let thread = select_thread(source, candidates)?;
    let column = start_utf16
        .checked_add(1)
        .ok_or(DefinitionRefusal::NoSymbol)?;
    Ok(DefinitionProbe {
        thread_id: thread.thread_id.clone(),
        symbol: DefinitionSymbol {
            side: position.side,
            line: position.line,
            start_utf16,
            bytes,
        },
        request: DefinitionRequest {
            thread_id: thread.thread_id.clone(),
            query: DefinitionQuery {
                path: path.clone(),
                line: position.line,
                column,
                expected_line: Some(line.text.clone()),
            },
            expected_head_sha: Some(revision.clone()),
        },
    })
}

/// The first target as a Files location, when it is workspace-relative.
///
/// # Errors
///
/// [`DefinitionRefusal::NoMatch`] for no target or one outside the workspace.
pub fn first_location(targets: Vec<DefinitionTarget>) -> Result<SourceLocation, DefinitionRefusal> {
    let target = targets
        .into_iter()
        .next()
        .filter(|target| workspace_relative(&target.path) && target.lines.start_line > 0)
        .ok_or(DefinitionRefusal::NoMatch)?;
    Ok(SourceLocation {
        path: target.path,
        lines: Some(SourceLines {
            start_line: target.lines.start_line,
            end_line: target.lines.start_line,
        }),
    })
}

/// A pending definition lookup: the verified targets, or an error text.
pub type DefinitionFuture = Pin<Box<dyn Future<Output = Result<Vec<DefinitionTarget>, String>>>>;

/// Sends a [`DefinitionRequest`] (`hover` selects `mode=hover`, otherwise `mode=first`).
#[derive(Clone)]
pub struct PullRequestDefinitionLookup(Rc<dyn Fn(DefinitionRequest, bool) -> DefinitionFuture>);

impl fmt::Debug for PullRequestDefinitionLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PullRequestDefinitionLookup")
    }
}

impl PullRequestDefinitionLookup {
    /// Looks up through the authorized environment's Conn Server connection. `conn-client` keeps
    /// targets only when Conn Server attests the request's `expectedHeadSha`.
    #[must_use]
    pub fn conn_server(connection: Connection) -> Self {
        Self::new(move |request, hover| {
            let connection = connection.clone();
            Box::pin(async move {
                connection
                    .first_source_definition(request, hover)
                    .await
                    .map_err(|error| error.to_string())
            })
        })
    }

    /// Any other lookup, such as a test double.
    pub fn new(lookup: impl Fn(DefinitionRequest, bool) -> DefinitionFuture + 'static) -> Self {
        Self(Rc::new(lookup))
    }

    pub(crate) fn lookup(&self, request: DefinitionRequest, hover: bool) -> DefinitionFuture {
        (self.0)(request, hover)
    }
}

/// How the shown pull request file resolves definitions: the lookup and the threads it may
/// use.
#[derive(Clone, Debug)]
pub struct PullRequestDefinitions {
    pub lookup: PullRequestDefinitionLookup,
    pub candidates: Vec<DefinitionCandidate>,
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use conn_contract::{RepositoryIdentityLocator, RepositoryOrigin};

    pub(crate) fn identity(key: &str, origin: Option<&str>) -> RepositoryIdentity {
        RepositoryIdentity {
            canonical_key: key.to_owned(),
            locator: RepositoryIdentityLocator {
                source: Default::default(),
                remote_name: "origin".to_owned(),
                remote_url: format!("https://{key}.git"),
            },
            web_url: None,
            root_path: None,
            display_name: None,
            provider: Some("github".to_owned()),
            owner: None,
            name: None,
            origin: origin.map(|key| RepositoryOrigin {
                canonical_key: key.to_owned(),
                remote_url: None,
                display_name: None,
            }),
        }
    }

    fn candidate(env: &str, thread: &str, key: Option<&str>) -> DefinitionCandidate {
        DefinitionCandidate {
            environment_id: env.to_owned(),
            thread_id: thread.to_owned(),
            repository: key.map(|key| identity(key, None)),
        }
    }

    fn source() -> PullRequestDiffSource {
        PullRequestDiffSource {
            environment_id: "env-1".to_owned(),
            project_id: "project-1".to_owned(),
            host: "github.com".to_owned(),
            expected_account_id: None,
            repository: "nckrtl/conn".to_owned(),
            number: 7,
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            change_type: ReviewDiffChangeType::Change,
            old_path: "app/Http/Controller.php".to_owned(),
            new_path: "app/Http/Controller.php".to_owned(),
            binary: false,
        }
    }

    fn row(kind: DiffLineKind, old: Option<u32>, new: Option<u32>, text: &str) -> DiffLine {
        DiffLine {
            kind,
            old_line: old,
            new_line: new,
            text: text.to_owned(),
        }
    }

    fn file() -> DiffFile {
        DiffFile {
            old_path: Some("app/Http/Controller.php".to_owned()),
            new_path: Some("app/Http/Controller.php".to_owned()),
            display_path: "app/Http/Controller.php".to_owned(),
            additions: 1,
            deletions: 1,
            is_binary: false,
            is_approximate: false,
            index: None,
            hunks: Vec::new(),
        }
    }

    const KEY: &str = "github.com/nckrtl/conn";

    #[test]
    fn only_a_thread_of_the_environment_bound_to_the_repository_serves() {
        let source = source();
        assert!(candidate("env-1", "t", Some(KEY)).serves(&source));
        assert!(candidate("env-1", "t", Some("GitHub.com/NCKRTL/Conn")).serves(&source));
        assert!(!candidate("env-2", "t", Some(KEY)).serves(&source));
        assert!(!candidate("env-1", "t", Some("github.com/nckrtl/other")).serves(&source));
        assert!(!candidate("env-1", "t", Some("gitlab.com/nckrtl/conn")).serves(&source));
        assert!(!candidate("env-1", "t", None).serves(&source));
        // A fork's checkout serves its origin's pull requests.
        let fork = DefinitionCandidate {
            repository: Some(identity("github.com/someone/conn", Some(KEY))),
            ..candidate("env-1", "t", None)
        };
        assert!(fork.serves(&source));
    }

    #[test]
    fn selection_needs_exactly_one_serving_thread() {
        let source = source();
        assert_eq!(
            select_thread(&source, &[]),
            Err(DefinitionRefusal::NoCandidate)
        );
        assert_eq!(
            select_thread(&source, &[candidate("env-2", "t1", Some(KEY))]),
            Err(DefinitionRefusal::NoCandidate)
        );
        let one = [
            candidate("env-1", "t1", Some(KEY)),
            candidate("env-1", "t2", Some("github.com/nckrtl/other")),
        ];
        assert_eq!(
            select_thread(&source, &one).map(|c| c.thread_id.as_str()),
            Ok("t1")
        );
        let same_twice = [
            candidate("env-1", "t1", Some(KEY)),
            candidate("env-1", "t1", Some(KEY)),
        ];
        assert!(select_thread(&source, &same_twice).is_ok());
        let two = [
            candidate("env-1", "t1", Some(KEY)),
            candidate("env-1", "t2", Some(KEY)),
        ];
        assert_eq!(
            select_thread(&source, &two),
            Err(DefinitionRefusal::Ambiguous)
        );
    }

    #[test]
    fn identifiers_use_utf16_columns_like_conn_files() {
        let text = "/*🦀*/ Cläss::run";
        // `C` is after `/*` (2), the crab (2 UTF-16 units), `*/` (2) and a space (1).
        let at = text.find('C').expect("C");
        let (bytes, col) = identifier_at(text, at + 3).expect("inside Cläss");
        assert_eq!((&text[bytes], col), ("Cläss", 7));
        let run = text.find("run").expect("run");
        assert_eq!(identifier_at(text, run).map(|(_, c)| c), Some(14));
        assert_eq!(identifier_at(text, text.find(':').expect(":")), None);
        assert_eq!(identifier_at(text, text.len()), None);
        assert_eq!(identifier_at("", 0), None);
    }

    #[test]
    fn a_probe_reads_the_side_revision_with_the_row_and_one_based_column() {
        let source = source();
        let candidates = [candidate("env-1", "thread-1", Some(KEY))];
        let added = row(DiffLineKind::Added, None, Some(12), "    User::find($id);");
        let probe = definition_probe(
            &source,
            &file(),
            &added,
            ReviewSide::Right,
            &added.text,
            6,
            &candidates,
        )
        .expect("probe");
        assert_eq!(probe.thread_id, "thread-1");
        assert_eq!(probe.request.thread_id, "thread-1");
        assert_eq!(probe.request.query.path, "app/Http/Controller.php");
        assert_eq!(probe.request.query.line, 12);
        assert_eq!(
            probe.request.query.column, 5,
            "`User` starts at UTF-16 column 4"
        );
        assert_eq!(
            probe.request.query.expected_line.as_deref(),
            Some("    User::find($id);")
        );
        assert_eq!(
            probe.request.expected_head_sha.as_deref(),
            Some("b".repeat(40).as_str())
        );
        assert_eq!(probe.symbol.bytes, 4..8);

        // A context row on the left half reads the base commit at its old line.
        let context = row(
            DiffLineKind::Context,
            Some(3),
            Some(4),
            "use App\\Models\\User;",
        );
        let left = definition_probe(
            &source,
            &file(),
            &context,
            ReviewSide::Left,
            &context.text,
            5,
            &candidates,
        )
        .expect("left probe");
        assert_eq!(left.request.query.line, 3);
        assert_eq!(
            left.request.expected_head_sha.as_deref(),
            Some("a".repeat(40).as_str())
        );
        let right = definition_probe(
            &source,
            &file(),
            &context,
            ReviewSide::Right,
            &context.text,
            5,
            &candidates,
        )
        .expect("right probe");
        assert_eq!(right.request.query.line, 4);
        assert_eq!(
            right.request.expected_head_sha.as_deref(),
            Some("b".repeat(40).as_str())
        );

        // A rename reads each side at its own path.
        let mut renamed = source;
        renamed.change_type = ReviewDiffChangeType::RenameChanged;
        renamed.old_path = "app/Old.php".to_owned();
        let left = definition_probe(
            &renamed,
            &file(),
            &context,
            ReviewSide::Left,
            &context.text,
            5,
            &candidates,
        )
        .expect("renamed left");
        assert_eq!(left.request.query.path, "app/Old.php");
    }

    #[test]
    fn probes_refuse_cleanly_and_never_guess() {
        let source = source();
        let candidates = [candidate("env-1", "thread-1", Some(KEY))];
        let added = row(DiffLineKind::Added, None, Some(12), "User::find();");
        let probe = |source: &PullRequestDiffSource,
                     line: &DiffLine,
                     side,
                     drawn: &str,
                     index,
                     candidates: &[DefinitionCandidate]| {
            definition_probe(source, &file(), line, side, drawn, index, candidates).map(|_| ())
        };

        let mut binary = source.clone();
        binary.binary = true;
        assert_eq!(
            probe(
                &binary,
                &added,
                ReviewSide::Right,
                &added.text,
                0,
                &candidates
            ),
            Err(DefinitionRefusal::BinaryFile)
        );

        let removed = row(DiffLineKind::Removed, Some(9), None, "User::find();");
        assert_eq!(
            probe(
                &source,
                &removed,
                ReviewSide::Left,
                &removed.text,
                0,
                &candidates
            ),
            Err(DefinitionRefusal::DeletedLine)
        );

        // An added row on the left half is not on that side.
        assert_eq!(
            probe(
                &source,
                &added,
                ReviewSide::Left,
                &added.text,
                0,
                &candidates
            ),
            Err(DefinitionRefusal::Unmapped)
        );
        let unnumbered = row(DiffLineKind::Added, None, None, "User::find();");
        assert_eq!(
            probe(
                &source,
                &unnumbered,
                ReviewSide::Right,
                &unnumbered.text,
                0,
                &candidates
            ),
            Err(DefinitionRefusal::Unmapped)
        );
        // A deleted file has no new side; an added one has no old side.
        let mut deleted = source.clone();
        deleted.change_type = ReviewDiffChangeType::Deleted;
        let context = row(DiffLineKind::Context, Some(1), Some(1), "User::find();");
        assert_eq!(
            probe(
                &deleted,
                &context,
                ReviewSide::Right,
                &context.text,
                0,
                &candidates
            ),
            Err(DefinitionRefusal::Unmapped)
        );
        let mut new = source.clone();
        new.change_type = ReviewDiffChangeType::New;
        assert_eq!(
            probe(
                &new,
                &context,
                ReviewSide::Left,
                &context.text,
                0,
                &candidates
            ),
            Err(DefinitionRefusal::Unmapped)
        );

        let mut rust = source.clone();
        rust.old_path = "src/lib.rs".to_owned();
        rust.new_path = "src/lib.rs".to_owned();
        assert_eq!(
            probe(
                &rust,
                &added,
                ReviewSide::Right,
                &added.text,
                0,
                &candidates
            ),
            Err(DefinitionRefusal::NotNavigable)
        );

        assert_eq!(
            probe(
                &source,
                &added,
                ReviewSide::Right,
                "Other::find();",
                0,
                &candidates
            ),
            Err(DefinitionRefusal::NoSymbol)
        );
        assert_eq!(
            probe(
                &source,
                &added,
                ReviewSide::Right,
                &added.text,
                4,
                &candidates
            ),
            Err(DefinitionRefusal::NoSymbol),
            "on `:`"
        );

        assert_eq!(
            probe(&source, &added, ReviewSide::Right, &added.text, 0, &[]),
            Err(DefinitionRefusal::NoCandidate)
        );
        let two = [
            candidate("env-1", "thread-1", Some(KEY)),
            candidate("env-1", "thread-2", Some(KEY)),
        ];
        assert_eq!(
            probe(&source, &added, ReviewSide::Right, &added.text, 0, &two),
            Err(DefinitionRefusal::Ambiguous)
        );
    }

    #[test]
    fn only_a_workspace_relative_first_target_navigates() {
        let target = |path: &str, line: usize| DefinitionTarget {
            path: path.to_owned(),
            lines: SourceLines {
                start_line: line,
                end_line: line + 4,
            },
        };
        assert_eq!(first_location(Vec::new()), Err(DefinitionRefusal::NoMatch));
        assert_eq!(
            first_location(vec![target("/etc/passwd", 1)]),
            Err(DefinitionRefusal::NoMatch)
        );
        assert_eq!(
            first_location(vec![target("../x.php", 1)]),
            Err(DefinitionRefusal::NoMatch)
        );
        assert_eq!(
            first_location(vec![target("app/User.php", 0)]),
            Err(DefinitionRefusal::NoMatch)
        );
        let location = first_location(vec![target("app/Models/User.php", 3), target("b.php", 1)])
            .expect("first");
        assert_eq!(location.path, "app/Models/User.php");
        assert_eq!(
            location.lines,
            Some(SourceLines {
                start_line: 3,
                end_line: 3
            })
        );
    }
}
