//! Revision-bound review coordinates for pull request diff views.
//!
//! A native diff view knows the rows it draws. GitHub needs a review comment's place as
//! `line`/`side` and, for a range, `start_line`/`start_side`, all relative to one
//! `(base_sha, head_sha)` pair. This module turns a selected row (or range of rows) into those
//! coordinates, the same way Conn Server's `conn-source-control` maps a submitted position:
//!
//! - an added line is the new (right) line;
//! - a deleted line is the old (left) line;
//! - a context line takes the side the user chose explicitly;
//! - a range whose start equals its end is a single-line comment.
//!
//! Every coordinate comes from a line the patch actually represents. When the revision is stale,
//! the file was omitted or cut off, the file is binary or approximate, or the line is absent, the
//! mapper returns a typed [`ReviewCoordinateRefusal`]. It never guesses an offset, the nearest
//! line or a display row number.

use crate::diff_parser::{DiffFile, DiffLine, DiffLineKind, parse_unified_diff};

/// The two commits a pull request diff compares.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReviewRevision {
    pub base_sha: String,
    pub head_sha: String,
}

impl ReviewRevision {
    #[must_use]
    pub fn new(base_sha: impl Into<String>, head_sha: impl Into<String>) -> Self {
        Self {
            base_sha: base_sha.into(),
            head_sha: head_sha.into(),
        }
    }

    fn is_valid(&self) -> bool {
        is_sha(&self.base_sha) && is_sha(&self.head_sha)
    }

    fn same_as(&self, other: &Self) -> bool {
        self.base_sha.eq_ignore_ascii_case(&other.base_sha)
            && self.head_sha.eq_ignore_ascii_case(&other.head_sha)
    }
}

/// Returns `true` for a 7..=64-character hex commit SHA, as `contracts/github-pr` accepts.
fn is_sha(s: &str) -> bool {
    (7..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A changed file by its paths at the base and at the head. A rename keeps both.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ReviewFileId {
    /// The path at the base. `None` for an added file.
    pub old_path: Option<String>,
    /// The path at the head. `None` for a deleted file.
    pub new_path: Option<String>,
}

impl ReviewFileId {
    #[must_use]
    pub fn new(old_path: Option<&str>, new_path: Option<&str>) -> Self {
        Self {
            old_path: old_path.map(str::to_owned),
            new_path: new_path.map(str::to_owned),
        }
    }

    /// The identity of a parsed diff file.
    #[must_use]
    pub fn of(file: &DiffFile) -> Self {
        Self::new(file.old_path.as_deref(), file.new_path.as_deref())
    }

    /// The path GitHub names the file by: the head path, or the base path for a deleted file.
    #[must_use]
    pub fn review_path(&self) -> Option<&str> {
        self.new_path.as_deref().or(self.old_path.as_deref())
    }

    fn names(&self, path: &str) -> bool {
        self.old_path.as_deref() == Some(path) || self.new_path.as_deref() == Some(path)
    }
}

/// A file the patch left out, with its change counts (`omittedFileStats`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmittedFileStat {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
}

/// A pull request patch bound to the revision it was produced for, with its metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewPatch {
    pub revision: ReviewRevision,
    /// The patch is incomplete (`truncated`).
    pub truncated: bool,
    /// The files the patch left out. A truncated patch with none listed may be cut anywhere.
    pub omitted_file_stats: Vec<OmittedFileStat>,
    /// The whole patch is an approximation, not the diff between the two commits.
    pub approximate: bool,
    pub files: Vec<DiffFile>,
}

impl ReviewPatch {
    /// Parses `patch` and binds it to `revision` with its `truncated` and `omittedFileStats`.
    #[must_use]
    pub fn parse(
        revision: ReviewRevision,
        patch: &str,
        truncated: bool,
        omitted_file_stats: Vec<OmittedFileStat>,
    ) -> Self {
        Self {
            revision,
            truncated,
            omitted_file_stats,
            approximate: false,
            files: parse_unified_diff(patch),
        }
    }

    /// Marks the whole patch as approximate.
    #[must_use]
    pub fn approximate(mut self, approximate: bool) -> Self {
        self.approximate = approximate;
        self
    }
}

/// The side of the diff a comment sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReviewSide {
    /// The base (old) side.
    Left,
    /// The head (new) side.
    Right,
}

impl ReviewSide {
    /// GitHub's `side`/`start_side` value.
    #[must_use]
    pub fn as_github(self) -> &'static str {
        match self {
            Self::Left => "LEFT",
            Self::Right => "RIGHT",
        }
    }
}

/// A selected diff row: its kind and line numbers as the view shows them, and for a context
/// row the side the user chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReviewLineSelection {
    pub kind: DiffLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    /// Required for a context row. For an added or deleted row it may be omitted, but when
    /// given it must match the row's own side.
    pub side: Option<ReviewSide>,
}

impl ReviewLineSelection {
    #[must_use]
    pub fn added(new_line: u32) -> Self {
        Self {
            kind: DiffLineKind::Added,
            old_line: None,
            new_line: Some(new_line),
            side: None,
        }
    }

    #[must_use]
    pub fn removed(old_line: u32) -> Self {
        Self {
            kind: DiffLineKind::Removed,
            old_line: Some(old_line),
            new_line: None,
            side: None,
        }
    }

    #[must_use]
    pub fn context(old_line: u32, new_line: u32, side: ReviewSide) -> Self {
        Self {
            kind: DiffLineKind::Context,
            old_line: Some(old_line),
            new_line: Some(new_line),
            side: Some(side),
        }
    }

    /// The selection of `line` with `side`. A context row needs `Some` side.
    #[must_use]
    pub fn of(line: &DiffLine, side: Option<ReviewSide>) -> Self {
        Self {
            kind: line.kind,
            old_line: line.old_line,
            new_line: line.new_line,
            side,
        }
    }

    /// The row's own place: an added row's new line on the right, a removed row's old line on
    /// the left, and a context row's line on the side chosen for it. This is the side and line
    /// [`map_review_coordinates`] uses, and the revision a lookup of the row must read
    /// (`head_sha` on the right, `base_sha` on the left).
    ///
    /// # Errors
    ///
    /// Refuses a context row without a side, a side that does not hold the row, and a missing
    /// or zero line number. It never guesses a line.
    pub fn position(&self) -> Result<ReviewLinePosition, ReviewCoordinateRefusal> {
        use ReviewCoordinateRefusal as Refusal;

        let nonzero = |n: Option<u32>| n.filter(|n| *n > 0).ok_or(Refusal::InvalidLine);
        let (side, line) = match self.kind {
            DiffLineKind::Added => {
                if self.old_line.is_some() {
                    return Err(Refusal::InvalidLine);
                }
                if self.side.is_some_and(|side| side != ReviewSide::Right) {
                    return Err(Refusal::SideMismatch);
                }
                (ReviewSide::Right, nonzero(self.new_line)?)
            }
            DiffLineKind::Removed => {
                if self.new_line.is_some() {
                    return Err(Refusal::InvalidLine);
                }
                if self.side.is_some_and(|side| side != ReviewSide::Left) {
                    return Err(Refusal::SideMismatch);
                }
                (ReviewSide::Left, nonzero(self.old_line)?)
            }
            DiffLineKind::Context => {
                let side = self.side.ok_or(Refusal::MissingSide)?;
                nonzero(self.old_line)?;
                nonzero(self.new_line)?;
                let line = match side {
                    ReviewSide::Left => self.old_line,
                    ReviewSide::Right => self.new_line,
                };
                (side, nonzero(line)?)
            }
        };
        Ok(ReviewLinePosition { line, side })
    }
}

/// A request for the coordinates of a comment on one row or a range of rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewCoordinateRequest {
    /// The revision the view showed when the user selected the rows.
    pub revision: ReviewRevision,
    pub file: ReviewFileId,
    /// The first row of a range. `None` for a single row.
    pub start: Option<ReviewLineSelection>,
    /// The row the comment ends on.
    pub end: ReviewLineSelection,
}

/// One endpoint in GitHub's terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReviewLinePosition {
    pub line: u32,
    pub side: ReviewSide,
}

/// Review comment coordinates bound to a revision and a file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewCoordinates {
    pub revision: ReviewRevision,
    pub file: ReviewFileId,
    /// GitHub's `path`.
    pub path: String,
    /// GitHub's `line` and `side`.
    pub end: ReviewLinePosition,
    /// GitHub's `start_line` and `start_side`. `None` for a single row.
    pub start: Option<ReviewLinePosition>,
}

/// Why no coordinates are available. Each case names what the caller must fix or refetch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewCoordinateRefusal {
    /// A revision SHA is not a 7..=64-character hex SHA.
    InvalidRevision,
    /// The selection was made on another revision than the patch's.
    StaleRevision {
        patch: ReviewRevision,
        requested: ReviewRevision,
    },
    /// The whole patch is an approximation.
    ApproximatePatch,
    /// The request names no path.
    MissingPath,
    /// The patch left this file out (`omittedFileStats`).
    FileOmitted { stat: OmittedFileStat },
    /// The patch is truncated and does not hold the file (or holds it cut off).
    PatchTruncated,
    /// No file in the patch has this identity.
    FileNotInPatch,
    /// A file shares a path with the request but has other base/head paths (such as a rename).
    FileIdentityMismatch { found: ReviewFileId },
    /// More than one file in the patch has this identity.
    AmbiguousFile,
    /// The file is binary: it has no lines to comment on.
    BinaryFile,
    /// The file's diff is an approximation.
    ApproximateFile,
    /// A hunk does not hold the lines its header counts.
    IncompleteHunk,
    /// A context row was selected without a side.
    MissingSide,
    /// The chosen side does not hold the row (such as `Left` for an added row).
    SideMismatch,
    /// The selection has no usable line number for its kind.
    InvalidLine,
    /// The patch does not hold the selected row.
    LineNotInPatch,
    /// The range's start comes after its end.
    RangeReversed,
    /// The range's endpoints are in different hunks, so lines between them are not shown.
    RangeNotContiguous,
}

impl std::fmt::Display for ReviewCoordinateRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            Self::InvalidRevision => "The diff revision is not a valid commit SHA.",
            Self::StaleRevision { .. } => "The diff changed since these lines were selected.",
            Self::ApproximatePatch => "This diff is approximate.",
            Self::MissingPath => "The selection names no file.",
            Self::FileOmitted { .. } => "This file's diff was left out.",
            Self::PatchTruncated => "This diff is truncated.",
            Self::FileNotInPatch => "This file is not in the diff.",
            Self::FileIdentityMismatch { .. } => "This file's paths differ in the diff.",
            Self::AmbiguousFile => "The diff holds this file more than once.",
            Self::BinaryFile => "Binary files have no lines to comment on.",
            Self::ApproximateFile => "This file's diff is approximate.",
            Self::IncompleteHunk => "This file's diff is incomplete.",
            Self::MissingSide => "Choose a side for this line.",
            Self::SideMismatch => "This line is not on the chosen side.",
            Self::InvalidLine => "This line has no line number.",
            Self::LineNotInPatch => "This line is not in the diff.",
            Self::RangeReversed => "The range starts after it ends.",
            Self::RangeNotContiguous => "The range spans lines the diff does not show.",
        };
        f.write_str(text)
    }
}

impl std::error::Error for ReviewCoordinateRefusal {}

/// Maps a selected row or range to revision-bound review coordinates, or refuses.
pub fn map_review_coordinates(
    patch: &ReviewPatch,
    request: &ReviewCoordinateRequest,
) -> Result<ReviewCoordinates, ReviewCoordinateRefusal> {
    use ReviewCoordinateRefusal as Refusal;

    if !patch.revision.is_valid() || !request.revision.is_valid() {
        return Err(Refusal::InvalidRevision);
    }
    if !patch.revision.same_as(&request.revision) {
        return Err(Refusal::StaleRevision {
            patch: patch.revision.clone(),
            requested: request.revision.clone(),
        });
    }
    if patch.approximate {
        return Err(Refusal::ApproximatePatch);
    }
    let path = request
        .file
        .review_path()
        .ok_or(Refusal::MissingPath)?
        .to_owned();
    if let Some(stat) = patch
        .omitted_file_stats
        .iter()
        .find(|stat| request.file.names(&stat.path))
    {
        return Err(Refusal::FileOmitted { stat: stat.clone() });
    }
    // A truncated patch that lists no omitted files may be cut anywhere, so no file is complete.
    if patch.truncated && patch.omitted_file_stats.is_empty() {
        return Err(Refusal::PatchTruncated);
    }

    let file = find_file(patch, &request.file)?;
    if file.is_binary {
        return Err(Refusal::BinaryFile);
    }
    if file.is_approximate {
        return Err(Refusal::ApproximateFile);
    }
    if file.hunks.iter().any(|hunk| !hunk_is_complete(hunk)) {
        return Err(if patch.truncated {
            Refusal::PatchTruncated
        } else {
            Refusal::IncompleteHunk
        });
    }

    let end = locate(file, &request.end)?;
    let start = match &request.start {
        None => None,
        Some(selection) => {
            let start = locate(file, selection)?;
            if start.hunk != end.hunk {
                return Err(Refusal::RangeNotContiguous);
            }
            if start.row > end.row {
                return Err(Refusal::RangeReversed);
            }
            (start.position != end.position).then_some(start.position)
        }
    };

    Ok(ReviewCoordinates {
        revision: patch.revision.clone(),
        file: request.file.clone(),
        path,
        end: end.position,
        start,
    })
}

fn find_file<'a>(
    patch: &'a ReviewPatch,
    id: &ReviewFileId,
) -> Result<&'a DiffFile, ReviewCoordinateRefusal> {
    let mut matches = patch
        .files
        .iter()
        .filter(|file| ReviewFileId::of(file) == *id);
    if let Some(file) = matches.next() {
        return if matches.next().is_some() {
            Err(ReviewCoordinateRefusal::AmbiguousFile)
        } else {
            Ok(file)
        };
    }
    let related = patch.files.iter().find(|file| {
        let found = ReviewFileId::of(file);
        [&id.old_path, &id.new_path]
            .into_iter()
            .flatten()
            .any(|path| found.names(path))
    });
    match related {
        Some(file) => Err(ReviewCoordinateRefusal::FileIdentityMismatch {
            found: ReviewFileId::of(file),
        }),
        None if patch.truncated => Err(ReviewCoordinateRefusal::PatchTruncated),
        None => Err(ReviewCoordinateRefusal::FileNotInPatch),
    }
}

fn hunk_is_complete(hunk: &crate::diff_parser::DiffHunk) -> bool {
    let old = hunk
        .lines
        .iter()
        .filter(|line| line.kind != DiffLineKind::Added)
        .count();
    let new = hunk
        .lines
        .iter()
        .filter(|line| line.kind != DiffLineKind::Removed)
        .count();
    u32::try_from(old).ok() == Some(hunk.old_count)
        && u32::try_from(new).ok() == Some(hunk.new_count)
}

struct Located {
    hunk: usize,
    row: usize,
    position: ReviewLinePosition,
}

fn locate(
    file: &DiffFile,
    selection: &ReviewLineSelection,
) -> Result<Located, ReviewCoordinateRefusal> {
    use ReviewCoordinateRefusal as Refusal;

    let ReviewLinePosition { line, side } = selection.position()?;

    file.hunks
        .iter()
        .enumerate()
        .find_map(|(hunk, h)| {
            h.lines
                .iter()
                .position(|row| {
                    row.kind == selection.kind
                        && row.old_line == selection.old_line
                        && row.new_line == selection.new_line
                })
                .map(|row| Located {
                    hunk,
                    row,
                    position: ReviewLinePosition { line, side },
                })
        })
        .ok_or(Refusal::LineNotInPatch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ReviewCoordinateRefusal as Refusal;

    const BASE: &str = "1111111111111111111111111111111111111111";
    const HEAD: &str = "2222222222222222222222222222222222222222";

    const PATCH: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1234567..89abcde 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,4 +10,5 @@ fn demo() {
 let a = 1;
-let b = 2;
+let b = 20;
+let c = 30;
 let d = 4;
 let e = 5;
@@ -40,2 +41,2 @@ fn later() {
 let x = 1;
-let y = 2;
+let y = 3;
diff --git a/old/name.rs b/new/name.rs
similarity index 90%
rename from old/name.rs
rename to new/name.rs
--- a/old/name.rs
+++ b/new/name.rs
@@ -3,2 +3,2 @@
 keep
-before
+after
diff --git a/gone.rs b/gone.rs
deleted file mode 100644
--- a/gone.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-one
-two
diff --git a/logo.png b/logo.png
Binary files a/logo.png and b/logo.png differ
";

    fn revision() -> ReviewRevision {
        ReviewRevision::new(BASE, HEAD)
    }

    fn patch() -> ReviewPatch {
        ReviewPatch::parse(revision(), PATCH, false, Vec::new())
    }

    fn lib() -> ReviewFileId {
        ReviewFileId::new(Some("src/lib.rs"), Some("src/lib.rs"))
    }

    fn request(
        file: ReviewFileId,
        start: Option<ReviewLineSelection>,
        end: ReviewLineSelection,
    ) -> ReviewCoordinateRequest {
        ReviewCoordinateRequest {
            revision: revision(),
            file,
            start,
            end,
        }
    }

    fn pos(line: u32, side: ReviewSide) -> ReviewLinePosition {
        ReviewLinePosition { line, side }
    }

    fn map(request: &ReviewCoordinateRequest) -> Result<ReviewCoordinates, Refusal> {
        map_review_coordinates(&patch(), request)
    }

    #[test]
    fn addition_maps_to_right_new_line() {
        let out = map(&request(lib(), None, ReviewLineSelection::added(11))).unwrap();
        assert_eq!(out.path, "src/lib.rs");
        assert_eq!(out.end, pos(11, ReviewSide::Right));
        assert_eq!(out.start, None);
        assert_eq!(out.revision, revision());
        assert_eq!(out.end.side.as_github(), "RIGHT");
    }

    #[test]
    fn deletion_maps_to_left_old_line() {
        let out = map(&request(lib(), None, ReviewLineSelection::removed(11))).unwrap();
        assert_eq!(out.end, pos(11, ReviewSide::Left));
        assert_eq!(out.end.side.as_github(), "LEFT");
    }

    #[test]
    fn context_line_takes_the_explicit_side() {
        let left = ReviewLineSelection::context(12, 13, ReviewSide::Left);
        let right = ReviewLineSelection::context(12, 13, ReviewSide::Right);
        assert_eq!(
            map(&request(lib(), None, left)).unwrap().end,
            pos(12, ReviewSide::Left)
        );
        assert_eq!(
            map(&request(lib(), None, right)).unwrap().end,
            pos(13, ReviewSide::Right)
        );
    }

    #[test]
    fn context_line_without_side_is_refused() {
        let mut selection = ReviewLineSelection::context(12, 13, ReviewSide::Left);
        selection.side = None;
        assert_eq!(
            map(&request(lib(), None, selection)),
            Err(Refusal::MissingSide)
        );
    }

    #[test]
    fn a_row_position_names_its_own_side_and_line_without_a_patch() {
        assert_eq!(
            ReviewLineSelection::added(11).position(),
            Ok(pos(11, ReviewSide::Right))
        );
        assert_eq!(
            ReviewLineSelection::removed(11).position(),
            Ok(pos(11, ReviewSide::Left))
        );
        assert_eq!(
            ReviewLineSelection::context(12, 13, ReviewSide::Left).position(),
            Ok(pos(12, ReviewSide::Left))
        );
        assert_eq!(
            ReviewLineSelection::context(12, 13, ReviewSide::Right).position(),
            Ok(pos(13, ReviewSide::Right))
        );
        let mut sideless = ReviewLineSelection::context(12, 13, ReviewSide::Left);
        sideless.side = None;
        assert_eq!(sideless.position(), Err(Refusal::MissingSide));
        let mut wrong = ReviewLineSelection::added(11);
        wrong.side = Some(ReviewSide::Left);
        assert_eq!(wrong.position(), Err(Refusal::SideMismatch));
        let mut zero = ReviewLineSelection::removed(1);
        zero.old_line = Some(0);
        assert_eq!(zero.position(), Err(Refusal::InvalidLine));
        let mut unnumbered = ReviewLineSelection::added(1);
        unnumbered.new_line = None;
        assert_eq!(unnumbered.position(), Err(Refusal::InvalidLine));
    }

    #[test]
    fn side_that_does_not_hold_the_row_is_refused() {
        let mut added = ReviewLineSelection::added(11);
        added.side = Some(ReviewSide::Left);
        assert_eq!(
            map(&request(lib(), None, added)),
            Err(Refusal::SideMismatch)
        );
        let mut removed = ReviewLineSelection::removed(11);
        removed.side = Some(ReviewSide::Right);
        assert_eq!(
            map(&request(lib(), None, removed)),
            Err(Refusal::SideMismatch)
        );
        let mut explicit = ReviewLineSelection::added(11);
        explicit.side = Some(ReviewSide::Right);
        assert!(map(&request(lib(), None, explicit)).is_ok());
    }

    #[test]
    fn absent_lines_are_refused_without_a_nearest_guess() {
        // Line 30 lies between the two hunks: not represented.
        let between = ReviewLineSelection::context(30, 30, ReviewSide::Right);
        assert_eq!(
            map(&request(lib(), None, between)),
            Err(Refusal::LineNotInPatch)
        );
        // Right numbers, wrong kind: new line 13 is context, not an addition.
        assert_eq!(
            map(&request(lib(), None, ReviewLineSelection::added(13))),
            Err(Refusal::LineNotInPatch)
        );
        // A context row whose old and new numbers do not pair up.
        let mismatched = ReviewLineSelection::context(12, 12, ReviewSide::Right);
        assert_eq!(
            map(&request(lib(), None, mismatched)),
            Err(Refusal::LineNotInPatch)
        );
        // Line numbers past the hunk.
        assert_eq!(
            map(&request(lib(), None, ReviewLineSelection::added(99))),
            Err(Refusal::LineNotInPatch)
        );
    }

    #[test]
    fn zero_or_missing_line_numbers_are_invalid() {
        assert_eq!(
            map(&request(lib(), None, ReviewLineSelection::added(0))),
            Err(Refusal::InvalidLine)
        );
        let mut no_new = ReviewLineSelection::added(11);
        no_new.new_line = None;
        assert_eq!(
            map(&request(lib(), None, no_new)),
            Err(Refusal::InvalidLine)
        );
        let mut both = ReviewLineSelection::removed(11);
        both.new_line = Some(11);
        assert_eq!(map(&request(lib(), None, both)), Err(Refusal::InvalidLine));
        let mut half_context = ReviewLineSelection::context(12, 13, ReviewSide::Left);
        half_context.new_line = None;
        assert_eq!(
            map(&request(lib(), None, half_context)),
            Err(Refusal::InvalidLine)
        );
    }

    #[test]
    fn range_maps_start_and_end_with_their_sides() {
        let out = map(&request(
            lib(),
            Some(ReviewLineSelection::removed(11)),
            ReviewLineSelection::context(12, 13, ReviewSide::Right),
        ))
        .unwrap();
        assert_eq!(out.start, Some(pos(11, ReviewSide::Left)));
        assert_eq!(out.end, pos(13, ReviewSide::Right));

        let additions = map(&request(
            lib(),
            Some(ReviewLineSelection::added(11)),
            ReviewLineSelection::added(12),
        ))
        .unwrap();
        assert_eq!(additions.start, Some(pos(11, ReviewSide::Right)));
        assert_eq!(additions.end, pos(12, ReviewSide::Right));
    }

    #[test]
    fn range_of_one_row_is_a_single_line_comment() {
        let out = map(&request(
            lib(),
            Some(ReviewLineSelection::added(11)),
            ReviewLineSelection::added(11),
        ))
        .unwrap();
        assert_eq!(out.start, None);
        assert_eq!(out.end, pos(11, ReviewSide::Right));
    }

    #[test]
    fn reversed_range_is_refused() {
        assert_eq!(
            map(&request(
                lib(),
                Some(ReviewLineSelection::added(12)),
                ReviewLineSelection::removed(11),
            )),
            Err(Refusal::RangeReversed)
        );
    }

    #[test]
    fn range_across_hunks_is_refused() {
        assert_eq!(
            map(&request(
                lib(),
                Some(ReviewLineSelection::added(11)),
                ReviewLineSelection::added(42),
            )),
            Err(Refusal::RangeNotContiguous)
        );
    }

    #[test]
    fn range_with_an_absent_endpoint_is_refused() {
        assert_eq!(
            map(&request(
                lib(),
                Some(ReviewLineSelection::added(5)),
                ReviewLineSelection::added(12),
            )),
            Err(Refusal::LineNotInPatch)
        );
    }

    #[test]
    fn rename_keeps_both_paths_and_names_the_new_path() {
        let renamed = ReviewFileId::new(Some("old/name.rs"), Some("new/name.rs"));
        let out = map(&request(
            renamed.clone(),
            None,
            ReviewLineSelection::removed(4),
        ))
        .unwrap();
        assert_eq!(out.path, "new/name.rs");
        assert_eq!(out.file, renamed);
        assert_eq!(out.end, pos(4, ReviewSide::Left));
        let ctx = ReviewLineSelection::context(3, 3, ReviewSide::Right);
        assert_eq!(
            map(&request(renamed, None, ctx)).unwrap().end,
            pos(3, ReviewSide::Right)
        );
    }

    #[test]
    fn rename_with_wrong_old_path_is_a_file_identity_mismatch() {
        let wrong = ReviewFileId::new(Some("new/name.rs"), Some("new/name.rs"));
        assert_eq!(
            map(&request(wrong, None, ReviewLineSelection::added(4))),
            Err(Refusal::FileIdentityMismatch {
                found: ReviewFileId::new(Some("old/name.rs"), Some("new/name.rs")),
            })
        );
    }

    #[test]
    fn deleted_file_is_named_by_its_old_path() {
        let gone = ReviewFileId::new(Some("gone.rs"), None);
        let out = map(&request(gone, None, ReviewLineSelection::removed(2))).unwrap();
        assert_eq!(out.path, "gone.rs");
        assert_eq!(out.end, pos(2, ReviewSide::Left));
    }

    #[test]
    fn unknown_or_pathless_file_is_refused() {
        let missing = ReviewFileId::new(Some("nope.rs"), Some("nope.rs"));
        assert_eq!(
            map(&request(missing, None, ReviewLineSelection::added(1))),
            Err(Refusal::FileNotInPatch)
        );
        assert_eq!(
            map(&request(
                ReviewFileId::new(None, None),
                None,
                ReviewLineSelection::added(1)
            )),
            Err(Refusal::MissingPath)
        );
    }

    #[test]
    fn binary_file_is_refused() {
        let logo = ReviewFileId::new(Some("logo.png"), Some("logo.png"));
        assert_eq!(
            map(&request(logo, None, ReviewLineSelection::added(1))),
            Err(Refusal::BinaryFile)
        );
    }

    #[test]
    fn approximate_file_and_patch_are_refused() {
        let mut approx = patch();
        approx.files[0].is_approximate = true;
        let req = request(lib(), None, ReviewLineSelection::added(11));
        assert_eq!(
            map_review_coordinates(&approx, &req),
            Err(Refusal::ApproximateFile)
        );
        assert_eq!(
            map_review_coordinates(&patch().approximate(true), &req),
            Err(Refusal::ApproximatePatch)
        );
    }

    #[test]
    fn stale_revision_is_refused() {
        let mut req = request(lib(), None, ReviewLineSelection::added(11));
        req.revision.head_sha = "3333333333333333333333333333333333333333".into();
        assert_eq!(
            map(&req),
            Err(Refusal::StaleRevision {
                patch: revision(),
                requested: req.revision.clone(),
            })
        );
        let mut base = request(lib(), None, ReviewLineSelection::added(11));
        base.revision.base_sha = "4444444".into();
        assert!(matches!(map(&base), Err(Refusal::StaleRevision { .. })));
        // Case differences are the same commit.
        let mut upper = request(lib(), None, ReviewLineSelection::added(11));
        upper.revision.head_sha = HEAD.to_ascii_uppercase();
        assert!(map(&upper).is_ok());
    }

    #[test]
    fn invalid_revision_is_refused() {
        let mut req = request(lib(), None, ReviewLineSelection::added(11));
        req.revision.head_sha = "main".into();
        assert_eq!(map(&req), Err(Refusal::InvalidRevision));
        let bad_patch = ReviewPatch::parse(ReviewRevision::new("", HEAD), PATCH, false, vec![]);
        assert_eq!(
            map_review_coordinates(
                &bad_patch,
                &request(lib(), None, ReviewLineSelection::added(11))
            ),
            Err(Refusal::InvalidRevision)
        );
    }

    #[test]
    fn omitted_file_is_refused_with_its_stats() {
        let stat = OmittedFileStat {
            path: "huge.json".into(),
            additions: 5000,
            deletions: 12,
        };
        let truncated = ReviewPatch::parse(revision(), PATCH, true, vec![stat.clone()]);
        let huge = ReviewFileId::new(Some("huge.json"), Some("huge.json"));
        assert_eq!(
            map_review_coordinates(
                &truncated,
                &request(huge, None, ReviewLineSelection::added(1))
            ),
            Err(Refusal::FileOmitted { stat })
        );
        // Files the patch does hold stay mappable.
        let out = map_review_coordinates(
            &truncated,
            &request(lib(), None, ReviewLineSelection::added(11)),
        )
        .unwrap();
        assert_eq!(out.end, pos(11, ReviewSide::Right));
        // A file neither held nor listed may lie past the cut.
        let other = ReviewFileId::new(Some("other.rs"), Some("other.rs"));
        assert_eq!(
            map_review_coordinates(
                &truncated,
                &request(other, None, ReviewLineSelection::added(1))
            ),
            Err(Refusal::PatchTruncated)
        );
    }

    #[test]
    fn omitted_renamed_file_matches_either_path() {
        let stat = OmittedFileStat {
            path: "new/name.rs".into(),
            additions: 1,
            deletions: 1,
        };
        let truncated = ReviewPatch::parse(revision(), PATCH, true, vec![stat.clone()]);
        let renamed = ReviewFileId::new(Some("old/name.rs"), Some("new/name.rs"));
        assert_eq!(
            map_review_coordinates(
                &truncated,
                &request(renamed, None, ReviewLineSelection::added(4))
            ),
            Err(Refusal::FileOmitted { stat })
        );
    }

    #[test]
    fn truncated_patch_without_omitted_list_is_refused() {
        let truncated = ReviewPatch::parse(revision(), PATCH, true, Vec::new());
        assert_eq!(
            map_review_coordinates(
                &truncated,
                &request(lib(), None, ReviewLineSelection::added(11))
            ),
            Err(Refusal::PatchTruncated)
        );
    }

    #[test]
    fn hunk_cut_short_is_refused() {
        let cut = "\
diff --git a/a.rs b/a.rs
--- a/a.rs
+++ b/a.rs
@@ -1,3 +1,4 @@
 one
+two
";
        let file = ReviewFileId::new(Some("a.rs"), Some("a.rs"));
        let req = request(file, None, ReviewLineSelection::added(2));
        let plain = ReviewPatch::parse(revision(), cut, false, Vec::new());
        assert_eq!(
            map_review_coordinates(&plain, &req),
            Err(Refusal::IncompleteHunk)
        );
        let stat = OmittedFileStat {
            path: "z.rs".into(),
            additions: 1,
            deletions: 0,
        };
        let truncated = ReviewPatch::parse(revision(), cut, true, vec![stat]);
        assert_eq!(
            map_review_coordinates(&truncated, &req),
            Err(Refusal::PatchTruncated)
        );
    }

    #[test]
    fn duplicate_file_is_ambiguous() {
        let twice = format!(
            "{}{}",
            PATCH,
            "diff --git a/gone.rs b/gone.rs\n--- a/gone.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-one\n"
        );
        let doubled = ReviewPatch::parse(revision(), &twice, false, Vec::new());
        let gone = ReviewFileId::new(Some("gone.rs"), None);
        assert_eq!(
            map_review_coordinates(
                &doubled,
                &request(gone, None, ReviewLineSelection::removed(1))
            ),
            Err(Refusal::AmbiguousFile)
        );
    }

    #[test]
    fn selection_from_a_parsed_row_round_trips() {
        let patch = patch();
        let row = &patch.files[0].hunks[0].lines[0];
        let selection = ReviewLineSelection::of(row, Some(ReviewSide::Left));
        let out = map_review_coordinates(&patch, &request(lib(), None, selection)).unwrap();
        assert_eq!(out.end, pos(10, ReviewSide::Left));
    }
}
