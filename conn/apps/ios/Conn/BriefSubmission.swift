import Foundation

// Save draft and Save and start for an accepted Orbit task brief proposal on iPhone. Pure Swift
// over the UniFFI submission types, with no DesignKit, SwiftUI or UIKit, so
// scripts/test_brief_submission.py builds and runs it on its own (brief_submission_check/).
//
// Hub does the saving (`OrbitCore.saveTaskDraft` / `saveAndStartTask`, one `POST /api/v1/tasks`).
// This file decides only what is sent, when it may be sent, and what an answer means:
//
// - A draft is built only from fields the Rust editor accepted (no field errors), never from chat
//   text or a field it refused, and always with `sourceLink: nil`.
// - One `submissionId` per proposal. Only "Discard and start over" mints another, and only while
//   no saved task is confirmed.
// - No answer (`Unreachable`) may have saved the draft: the exact snapshot is kept and editing is
//   locked until Retry resends it and Hub answers.
// - A confirmed save locks editing. A saved draft may still be started with Save and start, which
//   resends the same snapshot so Hub replays onto the same task.

/// The two submissions the sheet offers.
enum BriefSubmitAction: String, Hashable, Sendable {
    case saveDraft
    case saveAndStart

    var label: String {
        switch self {
        case .saveDraft: "Save draft"
        case .saveAndStart: "Save and start"
        }
    }
}

/// Where one proposal's submission lives in memory: the store's identity epoch (another account or
/// server is another epoch), the environment and thread showing the proposal, and the proposal.
struct BriefSubmissionKey: Hashable, Sendable {
    let identityEpoch: UInt64
    let environmentId: String
    let threadId: String
    let proposalId: String
}

/// The fields the Rust editor accepted, flattened for a submission. `nil` from the editor while it
/// holds any field error.
struct BriefSubmissionFields: Equatable, Sendable {
    let projectId: Int64
    let title: String
    /// The brief Rust rendered from the accepted fields.
    let brief: String
    let repo: String
    let baseRef: String
    let baseCommit: String
    let excludedChanges: [String]
    var issue: UInt32? = nil
    var mode: String? = nil
    var runner: FfiTaskRunner? = nil

    /// A Project, a non-blank title and a non-blank brief: what Hub needs before anything is sent.
    var isComplete: Bool {
        projectId > 0 && !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !brief.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    /// The Backlog draft Hub receives. Never carries a source link in this slice: a phone caller
    /// has no Gateway access for it (`node_access.required`).
    func draft(submissionId: String) -> FfiTaskDraftSubmission {
        FfiTaskDraftSubmission(
            projectId: projectId, title: title, brief: brief, status: "backlog", issue: issue, mode: mode,
            runner: runner, submissionId: submissionId, repo: repo, baseRef: baseRef, baseCommit: baseCommit,
            excludedChanges: excludedChanges.isEmpty ? nil : excludedChanges, sourceLink: nil)
    }
}

/// Hub's answer to the last request when it was not a saved task.
enum BriefSubmissionFailure: Equatable, Sendable {
    /// No answer: the draft may be saved. Editing stays locked until Retry gets one.
    case unreachable(message: String)
    /// This `submissionId` already saved a different request, as `taskId` when Hub names it.
    case conflict(taskId: Int64?, message: String)
    /// Hub refused members of the draft; the editor stays open for corrections.
    case validation(fields: [String: String], message: String)
    /// `repo` is not the Project's repository.
    case repositoryMismatch(message: String)
    /// Refused for this caller, such as `node_access.required`.
    case forbidden(code: String, message: String)
    /// Any other refusal (`status` 0 when it was refused before sending).
    case rejected(status: UInt16, code: String?, message: String)

    init(_ error: FfiTaskSubmitError) {
        switch error {
        case let .SubmissionConflict(taskId, message): self = .conflict(taskId: taskId, message: message)
        case let .Validation(fields, message): self = .validation(fields: fields, message: message)
        case let .RepositoryMismatch(message): self = .repositoryMismatch(message: message)
        case let .Forbidden(code, message): self = .forbidden(code: code, message: message)
        case let .Rejected(status, code, message): self = .rejected(status: status, code: code, message: message)
        case let .Unreachable(message): self = .unreachable(message: message)
        }
    }

    /// Whether Hub definitely saved nothing for this request, so the fields may be corrected.
    var isDefinitiveRefusal: Bool {
        switch self {
        case .validation, .repositoryMismatch, .forbidden, .rejected: true
        case .unreachable, .conflict: false
        }
    }

    /// One line for the sheet.
    var summary: String {
        switch self {
        case .unreachable:
            "No answer from Hub. The task may already be saved: Retry sends the same request again."
        case let .conflict(taskId, _):
            taskId.map { "This submission already saved task #\($0)." } ?? "This submission already saved a different task."
        case let .validation(_, message): message.isEmpty ? "Hub refused this draft." : message
        case let .repositoryMismatch(message): message.isEmpty ? "The repository is not this Project's repository." : message
        case let .forbidden(code, message): message.isEmpty ? "Hub refused this request (\(code))." : "\(message) (\(code))"
        case let .rejected(status, code, message):
            message.isEmpty ? "Hub refused this request (\(code ?? String(status)))." : message
        }
    }

    /// Hub's message per refused member (`.validation` only), sorted by member.
    var fieldErrors: [(field: String, message: String)] {
        guard case let .validation(fields, _) = self else { return [] }
        return fields.sorted { $0.key < $1.key }.map { (field: $0.key, message: $0.value) }
    }
}

/// One request the store sends. `token` ties its answer to this request only.
struct BriefSubmissionRequest: Equatable, Sendable {
    let action: BriefSubmitAction
    let draft: FfiTaskDraftSubmission
    let token: UInt64
}

/// One proposal's submission: its `submissionId`, what was sent, and Hub's last answer.
struct BriefSubmission: Equatable, Sendable {
    /// Kept across retries, the draft-to-start upgrade and a conflict.
    private(set) var submissionId: String
    /// The exact draft last sent, kept while Hub may hold it (sent, no answer, saved or conflict).
    private(set) var snapshot: FfiTaskDraftSubmission?
    /// The task Hub confirmed saving.
    private(set) var task: FfiTaskSummary?
    /// The request awaiting an answer.
    private(set) var pending: BriefSubmissionRequest?
    /// The action of the last request sent: what Retry resends.
    private(set) var lastAction: BriefSubmitAction?
    /// Hub's last answer when it was not a saved task.
    private(set) var failure: BriefSubmissionFailure?
    private var nextToken: UInt64 = 1

    init(submissionId: String = BriefSubmission.mintId()) {
        self.submissionId = submissionId
    }

    /// A fresh lower-case UUID.
    static func mintId() -> String { UUID().uuidString.lowercased() }

    var isInFlight: Bool { pending != nil }
    var isAmbiguous: Bool { if case .unreachable = failure { true } else { false } }
    var isConflict: Bool { if case .conflict = failure { true } else { false } }
    /// Hub recorded a start for the saved task.
    var startRequested: Bool { task?.startRequestedAt != nil }

    /// The task to name: the saved one, or the one a conflict reported.
    var taskId: Int64? {
        if let task { return task.id }
        if case let .conflict(taskId, _) = failure { return taskId }
        return nil
    }

    /// The editor's fields are read-only: a request is out, Hub may hold the draft, or saved it.
    var locksEditing: Bool { isInFlight || task != nil || isAmbiguous || isConflict }

    /// Whether `action` may be sent now, given the editor's accepted fields (`nil` while it holds
    /// errors) and whether the thread allows editing.
    func canSubmit(_ action: BriefSubmitAction, fields: BriefSubmissionFields?, editable: Bool) -> Bool {
        guard editable, !isInFlight else { return false }
        if let task {
            // A saved draft may only be started, with the snapshot that saved it.
            return action == .saveAndStart && task.startRequestedAt == nil && snapshot != nil && !isAmbiguous
        }
        if isAmbiguous || isConflict { return false }
        guard let fields else { return false }
        return fields.isComplete
    }

    /// Retry resends the exact snapshot after no answer.
    func canRetry(editable: Bool) -> Bool {
        editable && !isInFlight && isAmbiguous && snapshot != nil && lastAction != nil
    }

    /// "Discard and start over" is offered only while Hub may hold a task nobody confirmed.
    var canDiscard: Bool { !isInFlight && task == nil && (isAmbiguous || isConflict) }

    /// Starts `action`, or `nil` when it may not be sent now.
    mutating func submit(_ action: BriefSubmitAction, fields: BriefSubmissionFields?, editable: Bool) -> BriefSubmissionRequest? {
        guard canSubmit(action, fields: fields, editable: editable) else { return nil }
        let draft: FfiTaskDraftSubmission
        if task != nil, let snapshot {
            draft = snapshot
        } else if let fields {
            draft = fields.draft(submissionId: submissionId)
        } else {
            return nil
        }
        return send(action, draft)
    }

    /// Resends the exact snapshot with the same `submissionId` after no answer.
    mutating func retry(editable: Bool) -> BriefSubmissionRequest? {
        guard canRetry(editable: editable), let snapshot, let lastAction else { return nil }
        return send(lastAction, snapshot)
    }

    /// Hub's answer to `token`; an answer to any other request is dropped.
    mutating func complete(_ token: UInt64, _ result: Result<FfiTaskSummary, FfiTaskSubmitError>) {
        guard let pending, pending.token == token else { return }
        self.pending = nil
        switch result {
        case let .success(summary):
            task = summary
            failure = nil
        case let .failure(error):
            let failure = BriefSubmissionFailure(error)
            self.failure = failure
            // Hub saved nothing for this request: the fields may change and be sent again with the
            // same id. A saved task keeps its snapshot for Save and start.
            if failure.isDefinitiveRefusal, task == nil { snapshot = nil }
        }
    }

    /// Forgets what was sent and mints a fresh `submissionId`. The earlier request may already
    /// have created a Backlog task; the sheet says so before calling this.
    mutating func discard(newId: String = BriefSubmission.mintId()) {
        guard canDiscard else { return }
        submissionId = newId
        snapshot = nil
        failure = nil
        lastAction = nil
    }

    private mutating func send(_ action: BriefSubmitAction, _ draft: FfiTaskDraftSubmission) -> BriefSubmissionRequest {
        let request = BriefSubmissionRequest(action: action, draft: draft, token: nextToken)
        nextToken += 1
        snapshot = draft
        lastAction = action
        failure = nil
        pending = request
        return request
    }
}

/// Text for a confirmed task.
enum BriefSubmissionText {
    static func task(_ id: Int64) -> String { "#\(id)" }

    /// `Backlog · Start requested`, or `Backlog · Draft`.
    static func status(_ task: FfiTaskSummary) -> String {
        let status = name(task.status)
        return task.startRequestedAt != nil ? "\(status) · Start requested" : "\(status) · Draft"
    }

    static func name(_ status: FfiTaskStatus) -> String {
        switch status {
        case .backlog: "Backlog"
        case .todo: "Todo"
        case .reserved: "Reserved"
        case .running: "Running"
        case .reviewing: "Reviewing"
        case .settling: "Settling"
        case .waitingForReview: "Waiting for review"
        case .completed: "Completed"
        case .failed: "Failed"
        case .cancelled: "Cancelled"
        }
    }

    /// Hub's todo readiness, distinct from the editor's own checks.
    static func hubReadiness(_ readiness: FfiTaskTodoReadiness?) -> String {
        guard let readiness else { return "Hub did not report todo readiness." }
        if readiness.ready { return "Hub: ready for todo" }
        return readiness.issues.count == 1 ? "Hub: 1 issue before todo" : "Hub: \(readiness.issues.count) issues before todo"
    }
}

/// Where the sheet was opened, and where it is now, for a navigation recheck.
struct BriefSourceContext: Hashable, Sendable {
    let identityEpoch: UInt64
    let environmentId: String?
    let threadId: String
    /// The thread is still the store's open thread.
    let threadOpen: Bool
}

/// Whether the sheet may still navigate on behalf of its source thread.
enum BriefSourceCheck: Equatable, Sendable {
    case allowed
    /// Another account, server, environment or thread: the session the sheet came from is gone.
    case staleSession
    /// The source thread is no longer open here.
    case accessRevoked

    static func recheck(opened: BriefSourceContext, current: BriefSourceContext) -> Self {
        guard opened.identityEpoch == current.identityEpoch, opened.environmentId == current.environmentId,
              opened.environmentId != nil, opened.threadId == current.threadId else { return .staleSession }
        return current.threadOpen ? .allowed : .accessRevoked
    }

    var notice: String? {
        switch self {
        case .allowed: nil
        case .staleSession: "This proposal belongs to a session that has ended. Reopen the thread."
        case .accessRevoked: "This thread is no longer open here. Reopen it to continue."
        }
    }
}
