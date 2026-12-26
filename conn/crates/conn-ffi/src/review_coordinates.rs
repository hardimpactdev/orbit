//! A typed projection of [`conn_state::review_coordinates::map_review_coordinates`].
//!
//! The iPhone pull request review maps a selected diff row (or range) to GitHub coordinates here,
//! through the same shared Rust the desktop uses. Side, range, context and rename handling all
//! come from `conn-state`; this module only converts types. It adds one rule on top: both
//! revision SHAs must be full 40- or 64-character lowercase hex commit ids, the same pair the
//! Conn Server pull request transport requires (`ConnCore::pull_request`).

use conn_state::diff_parser::DiffLineKind;
use conn_state::review_coordinates::{
    OmittedFileStat, ReviewCoordinateRefusal, ReviewCoordinateRequest, ReviewCoordinates,
    ReviewFileId, ReviewLinePosition, ReviewLineSelection, ReviewPatch, ReviewRevision, ReviewSide,
};

/// Returns `true` for a full 40- (SHA-1) or 64-character (SHA-256) lowercase hex commit id.
pub(crate) fn is_full_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The two commits a pull request diff compares.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiReviewRevision {
    pub base_sha: String,
    pub head_sha: String,
}

impl FfiReviewRevision {
    fn is_full(&self) -> bool {
        is_full_sha(&self.base_sha) && is_full_sha(&self.head_sha)
    }
}

impl From<FfiReviewRevision> for ReviewRevision {
    fn from(revision: FfiReviewRevision) -> Self {
        Self::new(revision.base_sha, revision.head_sha)
    }
}

impl From<ReviewRevision> for FfiReviewRevision {
    fn from(revision: ReviewRevision) -> Self {
        Self {
            base_sha: revision.base_sha,
            head_sha: revision.head_sha,
        }
    }
}

/// The side of the diff a comment sits on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiReviewSide {
    /// The base (old) side, GitHub's `LEFT`.
    Left,
    /// The head (new) side, GitHub's `RIGHT`.
    Right,
}

impl From<FfiReviewSide> for ReviewSide {
    fn from(side: FfiReviewSide) -> Self {
        match side {
            FfiReviewSide::Left => Self::Left,
            FfiReviewSide::Right => Self::Right,
        }
    }
}

impl From<ReviewSide> for FfiReviewSide {
    fn from(side: ReviewSide) -> Self {
        match side {
            ReviewSide::Left => Self::Left,
            ReviewSide::Right => Self::Right,
        }
    }
}

/// The kind of a selected diff row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FfiReviewLineKind {
    Context,
    Added,
    Removed,
}

impl From<FfiReviewLineKind> for DiffLineKind {
    fn from(kind: FfiReviewLineKind) -> Self {
        match kind {
            FfiReviewLineKind::Context => Self::Context,
            FfiReviewLineKind::Added => Self::Added,
            FfiReviewLineKind::Removed => Self::Removed,
        }
    }
}

/// A selected diff row as the view shows it. A context row needs a `side`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiReviewLineSelection {
    pub kind: FfiReviewLineKind,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub side: Option<FfiReviewSide>,
}

impl From<FfiReviewLineSelection> for ReviewLineSelection {
    fn from(selection: FfiReviewLineSelection) -> Self {
        Self {
            kind: selection.kind.into(),
            old_line: selection.old_line,
            new_line: selection.new_line,
            side: selection.side.map(Into::into),
        }
    }
}

/// A file the patch left out (`omittedFileStats`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiReviewOmittedFile {
    pub path: String,
    pub additions: u64,
    pub deletions: u64,
}

impl From<FfiReviewOmittedFile> for OmittedFileStat {
    fn from(stat: FfiReviewOmittedFile) -> Self {
        Self {
            path: stat.path,
            additions: stat.additions,
            deletions: stat.deletions,
        }
    }
}

impl From<OmittedFileStat> for FfiReviewOmittedFile {
    fn from(stat: OmittedFileStat) -> Self {
        Self {
            path: stat.path,
            additions: stat.additions,
            deletions: stat.deletions,
        }
    }
}

/// One Conn Server diff page bound to the comparison it shows.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiReviewPatch {
    pub revision: FfiReviewRevision,
    /// The unified patch text of the page.
    pub patch: String,
    pub truncated: bool,
    pub omitted_file_stats: Vec<FfiReviewOmittedFile>,
    /// The whole patch is an approximation, not the diff between the two commits.
    pub approximate: bool,
}

/// A request for the coordinates of a comment on one row or a range of rows.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiReviewCoordinateRequest {
    /// The revision the view showed when the rows were selected.
    pub revision: FfiReviewRevision,
    /// The file's path at the base; `None` for an added file.
    pub old_path: Option<String>,
    /// The file's path at the head; `None` for a deleted file.
    pub new_path: Option<String>,
    /// The first row of a range; `None` for a single row.
    pub start: Option<FfiReviewLineSelection>,
    pub end: FfiReviewLineSelection,
}

/// One endpoint in GitHub's terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiReviewLinePosition {
    pub line: u32,
    pub side: FfiReviewSide,
}

impl From<ReviewLinePosition> for FfiReviewLinePosition {
    fn from(position: ReviewLinePosition) -> Self {
        Self {
            line: position.line,
            side: position.side.into(),
        }
    }
}

/// Review comment coordinates bound to a revision and a file.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct FfiReviewCoordinates {
    pub revision: FfiReviewRevision,
    pub old_path: Option<String>,
    pub new_path: Option<String>,
    /// GitHub's `path`.
    pub path: String,
    /// GitHub's `line` and `side`.
    pub end: FfiReviewLinePosition,
    /// GitHub's `start_line` and `start_side`; `None` for a single row.
    pub start: Option<FfiReviewLinePosition>,
}

impl From<ReviewCoordinates> for FfiReviewCoordinates {
    fn from(coordinates: ReviewCoordinates) -> Self {
        Self {
            revision: coordinates.revision.into(),
            old_path: coordinates.file.old_path,
            new_path: coordinates.file.new_path,
            path: coordinates.path,
            end: coordinates.end.into(),
            start: coordinates.start.map(Into::into),
        }
    }
}

/// Why no coordinates are available; mirrors [`ReviewCoordinateRefusal`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiReviewCoordinateRefusal {
    #[error("{message}")]
    InvalidRevision { message: String },
    #[error("{message}")]
    StaleRevision {
        message: String,
        patch: FfiReviewRevision,
        requested: FfiReviewRevision,
    },
    #[error("{message}")]
    ApproximatePatch { message: String },
    #[error("{message}")]
    MissingPath { message: String },
    #[error("{message}")]
    FileOmitted {
        message: String,
        stat: FfiReviewOmittedFile,
    },
    #[error("{message}")]
    PatchTruncated { message: String },
    #[error("{message}")]
    FileNotInPatch { message: String },
    #[error("{message}")]
    FileIdentityMismatch {
        message: String,
        found_old_path: Option<String>,
        found_new_path: Option<String>,
    },
    #[error("{message}")]
    AmbiguousFile { message: String },
    #[error("{message}")]
    BinaryFile { message: String },
    #[error("{message}")]
    ApproximateFile { message: String },
    #[error("{message}")]
    IncompleteHunk { message: String },
    #[error("{message}")]
    MissingSide { message: String },
    #[error("{message}")]
    SideMismatch { message: String },
    #[error("{message}")]
    InvalidLine { message: String },
    #[error("{message}")]
    LineNotInPatch { message: String },
    #[error("{message}")]
    RangeReversed { message: String },
    #[error("{message}")]
    RangeNotContiguous { message: String },
}

impl From<ReviewCoordinateRefusal> for FfiReviewCoordinateRefusal {
    fn from(refusal: ReviewCoordinateRefusal) -> Self {
        use ReviewCoordinateRefusal as R;
        let message = refusal.to_string();
        match refusal {
            R::InvalidRevision => Self::InvalidRevision { message },
            R::StaleRevision { patch, requested } => Self::StaleRevision {
                message,
                patch: patch.into(),
                requested: requested.into(),
            },
            R::ApproximatePatch => Self::ApproximatePatch { message },
            R::MissingPath => Self::MissingPath { message },
            R::FileOmitted { stat } => Self::FileOmitted {
                message,
                stat: stat.into(),
            },
            R::PatchTruncated => Self::PatchTruncated { message },
            R::FileNotInPatch => Self::FileNotInPatch { message },
            R::FileIdentityMismatch { found } => Self::FileIdentityMismatch {
                message,
                found_old_path: found.old_path,
                found_new_path: found.new_path,
            },
            R::AmbiguousFile => Self::AmbiguousFile { message },
            R::BinaryFile => Self::BinaryFile { message },
            R::ApproximateFile => Self::ApproximateFile { message },
            R::IncompleteHunk => Self::IncompleteHunk { message },
            R::MissingSide => Self::MissingSide { message },
            R::SideMismatch => Self::SideMismatch { message },
            R::InvalidLine => Self::InvalidLine { message },
            R::LineNotInPatch => Self::LineNotInPatch { message },
            R::RangeReversed => Self::RangeReversed { message },
            R::RangeNotContiguous => Self::RangeNotContiguous { message },
        }
    }
}

/// Maps a selected row or range of `patch` to revision-bound GitHub review coordinates.
///
/// # Errors
///
/// Refuses with a typed [`FfiReviewCoordinateRefusal`] whenever the shared mapper cannot place
/// the comment exactly, and with `InvalidRevision` unless both revisions are full commit ids.
#[uniffi::export]
pub fn map_review_coordinates(
    patch: FfiReviewPatch,
    request: FfiReviewCoordinateRequest,
) -> Result<FfiReviewCoordinates, FfiReviewCoordinateRefusal> {
    if !patch.revision.is_full() || !request.revision.is_full() {
        return Err(ReviewCoordinateRefusal::InvalidRevision.into());
    }
    let review_patch = ReviewPatch::parse(
        patch.revision.into(),
        &patch.patch,
        patch.truncated,
        patch
            .omitted_file_stats
            .into_iter()
            .map(Into::into)
            .collect(),
    )
    .approximate(patch.approximate);
    let request = ReviewCoordinateRequest {
        revision: request.revision.into(),
        file: ReviewFileId::new(request.old_path.as_deref(), request.new_path.as_deref()),
        start: request.start.map(Into::into),
        end: request.end.into(),
    };
    conn_state::review_coordinates::map_review_coordinates(&review_patch, &request)
        .map(Into::into)
        .map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "1111111111111111111111111111111111111111";
    const HEAD: &str = "2222222222222222222222222222222222222222";
    const PATCH: &str = concat!(
        "diff --git a/src/old.rs b/src/new.rs\n",
        "similarity index 90%\n",
        "rename from src/old.rs\n",
        "rename to src/new.rs\n",
        "--- a/src/old.rs\n",
        "+++ b/src/new.rs\n",
        "@@ -1,4 +1,4 @@\n",
        " fn a() {}\n",
        "-fn b() {}\n",
        "+fn c() {}\n",
        " fn d() {}\n",
        " fn e() {}\n",
    );

    fn revision() -> FfiReviewRevision {
        FfiReviewRevision {
            base_sha: BASE.into(),
            head_sha: HEAD.into(),
        }
    }

    fn patch() -> FfiReviewPatch {
        FfiReviewPatch {
            revision: revision(),
            patch: PATCH.into(),
            truncated: false,
            omitted_file_stats: Vec::new(),
            approximate: false,
        }
    }

    fn request(
        start: Option<FfiReviewLineSelection>,
        end: FfiReviewLineSelection,
    ) -> FfiReviewCoordinateRequest {
        FfiReviewCoordinateRequest {
            revision: revision(),
            old_path: Some("src/old.rs".into()),
            new_path: Some("src/new.rs".into()),
            start,
            end,
        }
    }

    fn row(
        kind: FfiReviewLineKind,
        old_line: Option<u32>,
        new_line: Option<u32>,
        side: Option<FfiReviewSide>,
    ) -> FfiReviewLineSelection {
        FfiReviewLineSelection {
            kind,
            old_line,
            new_line,
            side,
        }
    }

    #[test]
    fn review_coordinates_map_sides_ranges_and_renames_through_shared_rust() {
        let added = row(FfiReviewLineKind::Added, None, Some(2), None);
        let coordinates = map_review_coordinates(patch(), request(None, added)).unwrap();
        assert_eq!(coordinates.path, "src/new.rs");
        assert_eq!(coordinates.old_path.as_deref(), Some("src/old.rs"));
        assert_eq!(
            coordinates.end,
            FfiReviewLinePosition {
                line: 2,
                side: FfiReviewSide::Right
            }
        );
        assert_eq!(coordinates.start, None);

        let removed = row(FfiReviewLineKind::Removed, Some(2), None, None);
        let coordinates = map_review_coordinates(patch(), request(None, removed)).unwrap();
        assert_eq!(coordinates.end.side, FfiReviewSide::Left);

        let start = row(
            FfiReviewLineKind::Context,
            Some(1),
            Some(1),
            Some(FfiReviewSide::Right),
        );
        let end = row(
            FfiReviewLineKind::Context,
            Some(4),
            Some(4),
            Some(FfiReviewSide::Right),
        );
        let coordinates = map_review_coordinates(patch(), request(Some(start), end)).unwrap();
        assert_eq!(
            coordinates.start,
            Some(FfiReviewLinePosition {
                line: 1,
                side: FfiReviewSide::Right
            })
        );
        assert_eq!(coordinates.end.line, 4);
    }

    #[test]
    fn review_coordinates_refuse_context_without_side_and_absent_lines() {
        let context = row(FfiReviewLineKind::Context, Some(1), Some(1), None);
        assert!(matches!(
            map_review_coordinates(patch(), request(None, context)),
            Err(FfiReviewCoordinateRefusal::MissingSide { .. })
        ));
        let absent = row(FfiReviewLineKind::Added, None, Some(90), None);
        assert!(matches!(
            map_review_coordinates(patch(), request(None, absent)),
            Err(FfiReviewCoordinateRefusal::LineNotInPatch { .. })
        ));
    }

    #[test]
    fn review_coordinates_refuse_short_stale_and_approximate_revisions() {
        let added = row(FfiReviewLineKind::Added, None, Some(2), None);

        let mut short = request(None, added);
        short.revision.head_sha = "2222222".into();
        assert!(matches!(
            map_review_coordinates(patch(), short),
            Err(FfiReviewCoordinateRefusal::InvalidRevision { .. })
        ));

        let mut upper = request(None, added);
        upper.revision.head_sha = HEAD.replace('2', "A");
        assert!(matches!(
            map_review_coordinates(patch(), upper),
            Err(FfiReviewCoordinateRefusal::InvalidRevision { .. })
        ));

        let mut moved = request(None, added);
        moved.revision.head_sha = "3".repeat(40);
        assert!(matches!(
            map_review_coordinates(patch(), moved),
            Err(FfiReviewCoordinateRefusal::StaleRevision { .. })
        ));

        let mut approximate = patch();
        approximate.approximate = true;
        assert!(matches!(
            map_review_coordinates(approximate, request(None, added)),
            Err(FfiReviewCoordinateRefusal::ApproximatePatch { .. })
        ));
    }

    #[test]
    fn review_coordinates_refuse_omitted_files() {
        let mut omitted = patch();
        omitted.patch = String::new();
        omitted.truncated = true;
        omitted.omitted_file_stats = vec![FfiReviewOmittedFile {
            path: "src/new.rs".into(),
            additions: 1,
            deletions: 1,
        }];
        let added = row(FfiReviewLineKind::Added, None, Some(2), None);
        assert!(matches!(
            map_review_coordinates(omitted, request(None, added)),
            Err(FfiReviewCoordinateRefusal::FileOmitted { .. })
        ));
    }
}
