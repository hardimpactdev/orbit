import Foundation

/// The exact comparison a pull request diff shows: a full 40- or 64-character lowercase hex
/// base and head commit. Diff reads and review writes go to Station only with this pair
/// (`ConnCore.pullRequest` refuses anything shorter); nothing falls back to Hub's unpinned path.
struct PullRequestRevision: Hashable, Codable, Sendable {
    let baseSha: String
    let headSha: String

    init?(baseSha: String?, headSha: String?) {
        guard let baseSha, let headSha, Self.isFull(baseSha), Self.isFull(headSha) else { return nil }
        self.baseSha = baseSha
        self.headSha = headSha
    }

    static func isFull(_ sha: String) -> Bool {
        (sha.utf8.count == 40 || sha.utf8.count == 64)
            && sha.utf8.allSatisfy { (0x30...0x39).contains($0) || (0x61...0x66).contains($0) }
    }

    var ffi: FfiReviewRevision { FfiReviewRevision(baseSha: baseSha, headSha: headSha) }
    var payload: [String: Any] { ["baseSha": baseSha, "headSha": headSha] }
}

enum PullRequestReviewError: LocalizedError, Equatable {
    /// Station's detail names no full base and head commit, so nothing can be pinned.
    case unpinned
    /// A diff page shows another comparison than the one the review is bound to.
    case mixedRevisions
    /// No Station project holds this repository.
    case stationProjectNotFound
    /// The pull request's base or head moved since the diff was read.
    case moved
    /// A review that is not an approval needs a comment or a body.
    case empty
    /// The panel showed the pull request to another account than this iPhone's.
    case otherAccount
    /// The panel named an environment this iPhone is not connected to.
    case environmentUnavailable

    var errorDescription: String? {
        switch self {
        case .unpinned: "This pull request has no exact base and head commit yet. Refresh to try again."
        case .mixedRevisions: "The diff changed while it was loading. Refresh to review the new changes."
        case .stationProjectNotFound: "This repository is not a project on this Station."
        case .moved: "The pull request's base or head changed since these comments were written. They stay as drafts; refresh to review the new changes."
        case .empty: "Add a comment or a summary before submitting."
        case .otherAccount: "This pull request was opened for another account."
        case .environmentUnavailable: "This iPhone is not connected to that environment."
        }
    }
}

/// One Station diff page (`PullRequestDiffResult`).
struct PullRequestDiffPage: Decodable, Sendable {
    struct Omitted: Decodable, Sendable {
        let path: String
        let additions: Double?
        let deletions: Double?
    }
    let patch: String
    let nextCursor: String?
    let truncated: Bool
    let omittedFileStats: [Omitted]?
    let withheldFilesReadable: Bool?
    /// The comparison this page shows.
    let baseSha: String?
    let headSha: String?

    var revision: PullRequestRevision? { PullRequestRevision(baseSha: baseSha, headSha: headSha) }

    func source(_ revision: PullRequestRevision) -> FfiReviewPatch {
        FfiReviewPatch(
            revision: revision.ffi,
            patch: patch,
            truncated: truncated,
            omittedFileStats: (omittedFileStats ?? []).map {
                FfiReviewOmittedFile(path: $0.path,
                                     additions: UInt64(max(0, $0.additions ?? 0)),
                                     deletions: UInt64(max(0, $0.deletions ?? 0)))
            },
            approximate: false
        )
    }
}

/// One changed file of a pull request, bound to the comparison its diff page showed.
struct PullRequestFileChange: Identifiable, Sendable {
    var id: String { patch.path }
    let patch: FfiFilePatch
    let additions: Int
    let deletions: Int
    /// The comparison the diff page showed, and that page for the shared coordinate mapper.
    let revision: PullRequestRevision
    let source: FfiReviewPatch

    var kind: String {
        if patch.oldPath == nil || patch.oldPath == "/dev/null" { return "New" }
        if patch.newPath == nil || patch.newPath == "/dev/null" { return "Deleted" }
        return "Edited"
    }

    init(_ patch: FfiFilePatch, revision: PullRequestRevision, source: FfiReviewPatch) {
        self.patch = patch
        self.revision = revision
        self.source = source
        additions = patch.lines.count { $0.marker == "+" }
        deletions = patch.lines.count { $0.marker == "-" }
    }
}

/// The diff pages of one pull request, all on one exact comparison.
struct PullRequestDiff: Sendable {
    let revision: PullRequestRevision
    let files: [PullRequestFileChange]
    let omitted: [String]
    let canReadOmitted: Bool
    let truncated: Bool

    /// Binds `pages` to `revision`, refusing any page that shows another comparison (or names
    /// none) rather than mixing revisions in one review.
    static func assemble(_ pages: [PullRequestDiffPage], revision: PullRequestRevision) throws -> PullRequestDiff {
        var files: [PullRequestFileChange] = []
        var omitted = Set<String>()
        var canReadOmitted = false
        var truncated = false
        for page in pages {
            guard page.revision == revision else { throw PullRequestReviewError.mixedRevisions }
            let source = page.source(revision)
            files += parseFilePatches(patch: page.patch).map {
                PullRequestFileChange($0, revision: revision, source: source)
            }
            omitted.formUnion(page.omittedFileStats?.map(\.path) ?? [])
            if let readable = page.withheldFilesReadable { canReadOmitted = readable }
            truncated = truncated || page.truncated
        }
        return PullRequestDiff(
            revision: revision,
            files: files,
            omitted: omitted.subtracting(files.flatMap { [$0.patch.path, $0.patch.newPath, $0.patch.oldPath].compactMap { $0 } }).sorted(),
            canReadOmitted: canReadOmitted,
            truncated: truncated
        )
    }
}

/// A review comment's place, mapped by the shared Rust coordinates (`mapReviewCoordinates`).
enum PullRequestReviewComment {
    /// The Station draft for `line` (and, for a range, `start`), or the reason it cannot be placed.
    static func draft(file: PullRequestFileChange, line: FfiPatchLine, side: FfiReviewSide?,
                      start: (FfiPatchLine, FfiReviewSide?)? = nil, body: String) throws -> [String: Any] {
        try comment(file: file, line: line, side: side, start: start, body: body).payload
    }

    /// The pending comment for `line`, placed only by `mapReviewCoordinates`: a refused,
    /// approximate or omitted coordinate throws its refusal and nothing is drafted.
    static func comment(file: PullRequestFileChange, line: FfiPatchLine, side: FfiReviewSide?,
                        start: (FfiPatchLine, FfiReviewSide?)? = nil, body: String) throws -> PullRequestDraftComment {
        guard let end = selection(line, side) else { throw FfiReviewCoordinateRefusal.InvalidLine(message: "This line has no line number.") }
        let first = try start.map { line, side -> FfiReviewLineSelection in
            guard let s = selection(line, side) else { throw FfiReviewCoordinateRefusal.InvalidLine(message: "This line has no line number.") }
            return s
        }
        let coordinates = try mapReviewCoordinates(
            patch: file.source,
            request: FfiReviewCoordinateRequest(
                revision: file.revision.ffi,
                oldPath: path(file.patch.oldPath),
                newPath: path(file.patch.newPath),
                start: first,
                end: end
            )
        )
        return PullRequestDraftComment(
            path: coordinates.path,
            oldPath: coordinates.oldPath == coordinates.path ? nil : coordinates.oldPath,
            position: position(end, coordinates.end),
            startPosition: first.flatMap { first in coordinates.start.map { position(first, $0) } },
            body: body
        )
    }

    static func selection(_ line: FfiPatchLine, _ side: FfiReviewSide?) -> FfiReviewLineSelection? {
        switch line.marker {
        case "+": FfiReviewLineSelection(kind: .added, oldLine: nil, newLine: line.newLine, side: side)
        case "-": FfiReviewLineSelection(kind: .removed, oldLine: line.oldLine, newLine: nil, side: side)
        case " ": FfiReviewLineSelection(kind: .context, oldLine: line.oldLine, newLine: line.newLine, side: side)
        default: nil
        }
    }

    /// `PullRequestReviewPosition` for a mapped endpoint.
    static func position(_ selection: FfiReviewLineSelection, _ mapped: FfiReviewLinePosition) -> PullRequestReviewPosition {
        switch selection.kind {
        case .added: PullRequestReviewPosition(kind: .added, oldLine: nil, newLine: Int(mapped.line), side: nil)
        case .removed: PullRequestReviewPosition(kind: .deleted, oldLine: Int(mapped.line), newLine: nil, side: nil)
        case .context: PullRequestReviewPosition(
            kind: .context,
            oldLine: selection.oldLine.map { Int($0) },
            newLine: selection.newLine.map { Int($0) },
            side: mapped.side == .left ? "left" : "right"
        )
        }
    }

    private static func path(_ path: String?) -> String? {
        guard let path, path != "/dev/null" else { return nil }
        return path
    }
}


extension FfiReviewCoordinateRefusal {
    /// The shared mapper's own sentence (the generated `errorDescription` is a debug dump).
    var refusalMessage: String {
        switch self {
        case let .InvalidRevision(message), let .ApproximatePatch(message), let .MissingPath(message),
             let .PatchTruncated(message), let .FileNotInPatch(message), let .AmbiguousFile(message),
             let .BinaryFile(message), let .ApproximateFile(message), let .IncompleteHunk(message),
             let .MissingSide(message), let .SideMismatch(message), let .InvalidLine(message),
             let .LineNotInPatch(message), let .RangeReversed(message), let .RangeNotContiguous(message),
             let .StaleRevision(message, _, _), let .FileOmitted(message, _), let .FileIdentityMismatch(message, _, _):
            message
        }
    }
}
