// The UniFFI submission types Conn/BriefSubmission.swift reads, reduced to the members it uses,
// so the check builds without the generated bindings or the Rust library.
// test_brief_submission.py fails when a member here is missing from, or typed differently in,
// ConnCore/Generated/conn_ffi.swift.
import Foundation

struct FfiTaskRunner: Equatable, Hashable, Sendable {
    var node: String
    var vmTemplate: String
}

struct FfiTaskDraftSubmission: Equatable, Hashable, Sendable {
    var projectId: Int64
    var title: String
    var brief: String
    var status: String?
    var issue: UInt32?
    var mode: String?
    var runner: FfiTaskRunner?
    var submissionId: String?
    var repo: String?
    var baseRef: String?
    var baseCommit: String?
    var excludedChanges: [String]?
    var sourceLink: String?
}

struct FfiTaskReadinessIssue: Equatable, Hashable, Sendable {
    var code: String
    var message: String
}

struct FfiTaskTodoReadiness: Equatable, Hashable, Sendable {
    var ready: Bool
    var issues: [FfiTaskReadinessIssue]
}

struct FfiTaskStartWaiting: Equatable, Hashable, Sendable {
    var code: String
    var message: String
    var since: String?
    var position: Int64?
}

enum FfiTaskStatus: Equatable, Hashable, Sendable {
    case backlog, todo, reserved, running, reviewing, settling, waitingForReview, completed, failed, cancelled
}

struct FfiTaskSummary: Equatable, Hashable, Sendable {
    var id: Int64
    var title: String
    var status: FfiTaskStatus
    var todoReadiness: FfiTaskTodoReadiness?
    var startWaiting: FfiTaskStartWaiting?
    var startRequestedAt: String?
}

enum FfiTaskSubmitError: Swift.Error, Equatable, Hashable, Sendable {
    case SubmissionConflict(taskId: Int64?, message: String)
    case Validation(fields: [String: String], message: String)
    case RepositoryMismatch(message: String)
    case Forbidden(code: String, message: String)
    case Rejected(status: UInt16, code: String?, message: String)
    case Unreachable(message: String)
}
