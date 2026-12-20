import Foundation

// An accepted Orbit task brief proposal on iPhone: what the feed card and the preview sheet show,
// who may edit, and how an edit is checked. Every proposal rule and the readiness come from Rust
// (`conn-ffi` `briefProposalFields` / `briefProposalRevalidate`, which run the contract's `parse`
// and `render_brief`). Swift keeps no rule of its own.
//
// A proposal is never a task by itself: Save draft and Save and start live in
// BriefSubmission.swift, and nothing here runs a proposed command. The editor starts from the
// validated proposal alone, never from chat text, attachments, tool output or the workspace's files.

/// Whether the shown thread allows editing a proposal preview. Only a live, connected thread at
/// its tail, shown as the open thread itself, does; every other view is read-only.
enum BriefProposalAccess: Hashable, Sendable {
    case editable
    /// The scope is not connected (offline, connecting, reconnecting or failed).
    case disconnected
    /// The feed is reading older history, not the thread's tail.
    case history
    /// The feed shows a retained copy (a covered thread during navigation), not the open thread.
    case restricted

    init(connected: Bool, readingHistory: Bool, openThread: Bool) {
        if !openThread {
            self = .restricted
        } else if !connected {
            self = .disconnected
        } else if readingHistory {
            self = .history
        } else {
            self = .editable
        }
    }

    var canEdit: Bool { self == .editable }

    /// Why the preview is read-only; `nil` while editable.
    var notice: String? {
        switch self {
        case .editable: nil
        case .disconnected: "Read-only while disconnected. Reconnect to edit this preview."
        case .history: "Read-only while reading history. Jump to the latest message to edit this preview."
        case .restricted: "Read-only: this thread is not open for editing here."
        }
    }
}

/// How the proposal's confirmed `base_commit` compares with the latest base commit known for the
/// thread. The proposal's own SHA is always shown as it is; this never replaces it.
enum BriefProposalBaseCheck: Hashable, Sendable {
    /// Nothing newer is known: Commander has not checked `base_ref` against the proposal's commit.
    case unverified
    /// The latest known base is the same commit.
    case matches
    /// The latest known base is a different commit.
    case changed(latest: String)

    /// Compares `proposed` with `latestKnown`. A missing or malformed latest base is unverified,
    /// never a mismatch.
    static func check(proposed: String, latestKnown: String?) -> Self {
        guard let latestKnown, isFullCommit(latestKnown) else { return .unverified }
        return latestKnown == proposed ? .matches : .changed(latest: latestKnown)
    }

    /// A full, lowercase, 40-character hex commit SHA.
    static func isFullCommit(_ sha: String) -> Bool {
        sha.utf8.count == 40 && sha.utf8.allSatisfy { (0x30...0x39).contains($0) || (0x61...0x66).contains($0) }
    }

    var isChanged: Bool { if case .changed = self { true } else { false } }

    /// One line under the base commit.
    var label: String {
        switch self {
        case .unverified: "Unverified: Commander has not checked base_ref against this commit."
        case .matches: "Matches the latest base known in this thread."
        case let .changed(latest): "Base changed: a newer proposal in this thread uses \(latest)."
        }
    }
}

/// Reads proposals out of a thread snapshot's feed details.
enum BriefProposalFeed {
    static func proposal(_ detail: FfiFeedDetail?) -> FfiBriefProposal? {
        if case let .briefProposal(proposal) = detail { proposal } else { nil }
    }

    /// The latest base commit the thread knows for `proposalId`'s proposal: the `base_commit` of the
    /// newest proposal after it in `orderedEntryIds` for the same repo and `base_ref`. `nil` when
    /// there is none, so the proposal's base stays unverified.
    static func latestKnownBase(for proposalId: String, orderedEntryIds: [String],
                                details: [String: FfiFeedDetail]) -> String? {
        guard let shown = proposal(details[proposalId]),
              let index = orderedEntryIds.firstIndex(of: proposalId) else { return nil }
        for id in orderedEntryIds[(index + 1)...].reversed() {
            if let later = proposal(details[id]), later.repo == shown.repo, later.baseRef == shown.baseRef {
                return later.baseCommit
            }
        }
        return nil
    }

    static func baseCheck(for proposalId: String, orderedEntryIds: [String],
                          details: [String: FfiFeedDetail]) -> BriefProposalBaseCheck {
        guard let shown = proposal(details[proposalId]) else { return .unverified }
        return .check(proposed: shown.baseCommit,
                      latestKnown: latestKnownBase(for: proposalId, orderedEntryIds: orderedEntryIds, details: details))
    }
}

/// A preview sheet's transient edit of one proposal. It lives only as long as the sheet: Cancel,
/// a swipe down, or a thread, account, connection or access change drops it, and nothing is saved.
struct BriefProposalEditor: Equatable {
    /// The validated proposal the feed holds. Identity, base, deliverables and subtasks always come from it.
    let original: FfiBriefProposal
    let access: BriefProposalAccess
    private(set) var fields: FfiBriefProposalFields
    /// The last valid draft, with Rust's readiness and rendered brief.
    private(set) var preview: FfiBriefProposal
    private(set) var errors: [FfiBriefFieldError] = []
    private(set) var edited = false

    init(original: FfiBriefProposal, access: BriefProposalAccess) {
        self.original = original
        self.access = access
        self.fields = briefProposalFields(proposal: original)
        self.preview = original
    }

    var canEdit: Bool { access.canEdit }
    var readiness: FfiBriefReadiness { preview.readiness }

    /// Checks `next` in Rust. A read-only editor ignores it. A refused edit keeps the last valid preview.
    mutating func update(_ next: FfiBriefProposalFields) {
        guard canEdit, next != fields else { return }
        fields = next
        let result = briefProposalRevalidate(original: original, fields: next)
        if let draft = result.draft { preview = draft }
        errors = result.errors
        edited = result.edited
    }

    /// What Save draft and Save and start may send: the accepted preview's title and the brief Rust
    /// rendered, with the validated proposal's Project, repository, base and excluded changes.
    /// `nil` while any field error stands, so a refused edit is never sent as its last valid draft.
    var submissionFields: BriefSubmissionFields? {
        guard errors.isEmpty else { return nil }
        return BriefSubmissionFields(
            projectId: original.projectId, title: preview.title, brief: preview.briefMarkdown, repo: original.repo,
            baseRef: original.baseRef, baseCommit: original.baseCommit, excludedChanges: preview.excludedChanges)
    }

    /// The messages for one editable field (`title`, `problem`, `expected_outcome`, `guardrails`,
    /// `proof`, `excluded_changes`), including its items (`guardrails.1`).
    func errors(for field: String) -> [String] {
        errors.filter { Self.field($0.field) == field }.map(\.message)
    }

    /// Errors that name no editable field, such as the whole proposal or its base.
    var otherErrors: [String] {
        errors.filter { !Self.editableFields.contains(Self.field($0.field)) }
            .map { $0.field.isEmpty ? $0.message : "\($0.field): \($0.message)" }
    }

    static let editableFields: Set<String> = ["title", "problem", "expected_outcome", "guardrails", "proof", "excluded_changes"]

    private static func field(_ path: String) -> String {
        String(path.prefix { $0 != "." && $0 != "[" })
    }
}

/// Plain text for the card and the sheet.
enum BriefProposalText {
    static func project(_ p: FfiBriefProposal) -> String {
        let name = p.projectName.flatMap { $0.isEmpty ? nil : $0 }
        return name.map { "\($0) (\(p.projectSlug), #\(p.projectId))" } ?? "\(p.projectSlug) (#\(p.projectId))"
    }

    static func readiness(_ r: FfiBriefReadiness) -> String {
        if r.ready { return "Ready for todo" }
        return r.issues.count == 1 ? "1 issue before todo" : "\(r.issues.count) issues before todo"
    }

    /// `3 deliverables`, or `2 subtasks` when the work is split.
    static func scope(_ p: FfiBriefProposal) -> String {
        if !p.subtasks.isEmpty {
            return p.subtasks.count == 1 ? "1 subtask" : "\(p.subtasks.count) subtasks"
        }
        return p.deliverables.count == 1 ? "1 deliverable" : "\(p.deliverables.count) deliverables"
    }

    struct Deliverable: Hashable {
        let kind: String
        let id: String
        let description: String
        let detail: String
    }

    /// A deliverable as one row. A command is only described: Commander never runs it.
    static func deliverable(_ d: FfiBriefDeliverable) -> Deliverable {
        switch d {
        case let .file(id, description, path, change):
            let how = switch change {
            case .created: "created"
            case .modified: "modified"
            case .any: "any change"
            }
            return Deliverable(kind: "File", id: id, description: description, detail: "\(path) (\(how))")
        case let .command(id, description, command, directory, failsOnBase, paths):
            var detail = "\(command) in \(directory)"
            if let paths, !paths.isEmpty { detail += " · paths: " + paths.joined(separator: ", ") }
            if failsOnBase == true { detail += " · fails on base" }
            return Deliverable(kind: "Command", id: id, description: description, detail: detail)
        case let .review(id, description):
            return Deliverable(kind: "Review", id: id, description: description, detail: "")
        }
    }

    static func guardrail(_ g: FfiBriefGuardrail) -> String { "\(g.label): \(g.text)" }
}

/// The proposal entry whose preview sheet is open.
struct BriefPreviewRequest: Identifiable, Hashable {
    let proposalId: String
    var id: String { proposalId }
}
