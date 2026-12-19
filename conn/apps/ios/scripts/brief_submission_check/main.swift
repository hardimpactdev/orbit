// Exercises Conn/BriefSubmission.swift on its own, without DesignKit, SwiftUI, the generated
// bindings or the app target (ffi_stubs.swift stands in for the UniFFI types it reads):
//
//     xcrun swiftc -swift-version 6 ../../Conn/BriefSubmission.swift ffi_stubs.swift main.swift
//
// test_brief_submission.py builds and runs it; it exits non-zero after listing every failing case.
import Foundation

nonisolated(unsafe) var failures: [String] = []
func expect<T: Equatable>(_ actual: T, _ expected: T, _ what: String) {
    if actual != expected { failures.append("\(what): got \(actual), want \(expected)") }
}

let fields = BriefSubmissionFields(
    projectId: 78, title: "Restart reconstruction", brief: "# Restart reconstruction\n\nRendered by Rust.",
    repo: "hardimpactdev/orbit", baseRef: "main", baseCommit: "adc09b33a9de0c95ed4b6efb506a56494ee1a947",
    excludedChanges: ["No Hub writes."])

func summary(id: Int64 = 812, started: Bool = false, readiness: FfiTaskTodoReadiness? = FfiTaskTodoReadiness(ready: true, issues: [])) -> FfiTaskSummary {
    FfiTaskSummary(id: id, title: fields.title, status: .backlog, todoReadiness: readiness,
                   startWaiting: started ? FfiTaskStartWaiting(code: "instance", message: "Waiting for an Instance", since: nil, position: 1) : nil,
                   startRequestedAt: started ? "2026-12-19T10:00:00Z" : nil)
}

// MARK: The draft Hub receives

let draft = fields.draft(submissionId: "11111111-1111-4111-8111-111111111111")
expect(draft.projectId, 78, "project from the validated proposal")
expect(draft.brief, fields.brief, "brief is Rust's rendered brief")
expect(draft.status, "backlog", "always Backlog")
expect(draft.sourceLink, nil, "never a source link")
expect(draft.repo, "hardimpactdev/orbit", "repo")
expect(draft.baseRef, "main", "base ref")
expect(draft.baseCommit, fields.baseCommit, "base commit paired with the ref")
expect(draft.excludedChanges, ["No Hub writes."], "excluded changes")
expect(draft.submissionId, "11111111-1111-4111-8111-111111111111", "submission id")
let noExclusions = BriefSubmissionFields(projectId: 78, title: "t", brief: "b", repo: "r", baseRef: "main",
                                         baseCommit: fields.baseCommit, excludedChanges: [])
expect(noExclusions.draft(submissionId: "x").excludedChanges, nil, "empty excluded changes are left out")
expect(BriefSubmissionFields(projectId: 78, title: "  ", brief: "b", repo: "r", baseRef: "m", baseCommit: "c",
                             excludedChanges: []).isComplete, false, "a blank title is incomplete")
expect(BriefSubmissionFields(projectId: 0, title: "t", brief: "b", repo: "r", baseRef: "m", baseCommit: "c",
                             excludedChanges: []).isComplete, false, "no Project is incomplete")
expect(BriefSubmissionFields(projectId: 78, title: "t", brief: "\n", repo: "r", baseRef: "m", baseCommit: "c",
                             excludedChanges: []).isComplete, false, "a blank brief is incomplete")
let minted = BriefSubmission.mintId()
expect(UUID(uuidString: minted) != nil && minted == minted.lowercased(), true, "a minted id is a lower-case UUID")

// MARK: Gating

var gated = BriefSubmission()
expect(gated.canSubmit(.saveDraft, fields: nil, editable: true), false, "field errors disable Save draft")
expect(gated.canSubmit(.saveAndStart, fields: nil, editable: true), false, "field errors disable Save and start")
expect(gated.submit(.saveDraft, fields: nil, editable: true), nil, "nothing is sent with field errors")
expect(gated.canSubmit(.saveDraft, fields: fields, editable: false), false, "read-only and history views refuse")
expect(gated.submit(.saveAndStart, fields: fields, editable: false), nil, "nothing is sent read-only")
expect(gated.isInFlight, false, "a refused submit sends nothing")

// MARK: Save draft, then Save and start onto the same task

var s = BriefSubmission(submissionId: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
let first = s.submit(.saveDraft, fields: fields, editable: true)!
expect(first.action, .saveDraft, "save draft")
expect(s.locksEditing, true, "a request in flight locks editing")
expect(s.submit(.saveDraft, fields: fields, editable: true), nil, "a double tap sends nothing")
expect(s.submit(.saveAndStart, fields: fields, editable: true), nil, "the other action waits too")
s.complete(first.token + 99, .success(summary()))
expect(s.isInFlight, true, "an answer to another request is dropped")
s.complete(first.token, .success(summary()))
expect(s.task?.id, 812, "Hub's task")
expect(s.locksEditing, true, "a saved task locks editing")
expect(BriefSubmissionText.status(s.task!), "Backlog · Draft", "a saved draft")
expect(s.canSubmit(.saveDraft, fields: fields, editable: true), false, "a saved draft is not saved again")
expect(s.canSubmit(.saveAndStart, fields: fields, editable: true), true, "a saved draft may start")
let edited = BriefSubmissionFields(projectId: 78, title: "Edited later", brief: "other", repo: fields.repo,
                               baseRef: fields.baseRef, baseCommit: fields.baseCommit, excludedChanges: [])
let start = s.submit(.saveAndStart, fields: edited, editable: true)!
expect(start.draft, first.draft, "Save and start resends the exact saved snapshot")
expect(start.draft.submissionId, "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa", "one submission id")
s.complete(start.token, .success(summary(started: true, readiness: FfiTaskTodoReadiness(ready: false, issues: [
    FfiTaskReadinessIssue(code: "proof.missing", message: "Add a proof"),
]))))
expect(s.startRequested, true, "Start requested")
expect(BriefSubmissionText.status(s.task!), "Backlog · Start requested", "Backlog, start pending")
expect(BriefSubmissionText.hubReadiness(s.task!.todoReadiness), "Hub: 1 issue before todo", "Hub readiness")
expect(BriefSubmissionText.hubReadiness(nil), "Hub did not report todo readiness.", "no Hub readiness")
expect(s.canSubmit(.saveAndStart, fields: fields, editable: true), false, "a recorded start completes both")
expect(s.canSubmit(.saveDraft, fields: fields, editable: true), false, "a recorded start completes both (draft)")
expect(s.canDiscard, false, "a confirmed task is never discarded")
expect(BriefSubmissionText.task(812), "#812", "task id text")

// Save and start straight away.
var direct = BriefSubmission()
let go = direct.submit(.saveAndStart, fields: fields, editable: true)!
expect(go.action, .saveAndStart, "save and start")
direct.complete(go.token, .success(summary(started: true)))
expect(direct.startRequested, true, "started at once")

// MARK: No answer: locked, Retry resends the snapshot, only Discard mints a new id

var u = BriefSubmission(submissionId: "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
let sent = u.submit(.saveDraft, fields: fields, editable: true)!
u.complete(sent.token, .failure(.Unreachable(message: "timed out")))
expect(u.isAmbiguous, true, "no answer is ambiguous")
expect(u.locksEditing, true, "no answer locks editing")
expect(u.snapshot, sent.draft, "the exact snapshot is kept")
expect(u.canSubmit(.saveDraft, fields: edited, editable: true), false, "no new submit after no answer")
expect(u.submit(.saveAndStart, fields: edited, editable: true), nil, "Save and start waits for Retry")
expect(u.canRetry(editable: false), false, "Retry needs the live thread")
let again = u.retry(editable: true)!
expect(again.draft, sent.draft, "Retry resends the exact snapshot")
expect(again.action, .saveDraft, "Retry repeats the action")
expect(u.retry(editable: true), nil, "Retry is not doubled")
u.complete(again.token, .failure(.Unreachable(message: "again")))
expect(u.submissionId, "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb", "never a new id on its own")
expect(u.canDiscard, true, "Discard and start over is offered")
u.discard(newId: "cccccccc-cccc-4ccc-8ccc-cccccccccccc")
expect(u.submissionId, "cccccccc-cccc-4ccc-8ccc-cccccccccccc", "Discard mints a fresh id")
expect(u.locksEditing, false, "Discard unlocks editing")
expect(u.snapshot, nil, "Discard forgets the snapshot")
let fresh = u.submit(.saveDraft, fields: edited, editable: true)!
expect(fresh.draft.submissionId, "cccccccc-cccc-4ccc-8ccc-cccccccccccc", "the next request uses the fresh id")
expect(fresh.draft.title, "Edited later", "the next request sends the corrected fields")
u.complete(fresh.token, .success(summary(id: 900)))
expect(u.task?.id, 900, "a definitive answer after the new id")

// Retry that gets an answer settles it.
var r = BriefSubmission()
let r1 = r.submit(.saveAndStart, fields: fields, editable: true)!
r.complete(r1.token, .failure(.Unreachable(message: "")))
let r2 = r.retry(editable: true)!
expect(r2.action, .saveAndStart, "Retry repeats Save and start")
r.complete(r2.token, .success(summary(started: true)))
expect(r.startRequested, true, "Retry confirmed the start")
expect(r.isAmbiguous, false, "a definitive answer ends the ambiguity")

// MARK: Conflict: no new id, no second task

var c = BriefSubmission(submissionId: "dddddddd-dddd-4ddd-8ddd-dddddddddddd")
let c1 = c.submit(.saveDraft, fields: fields, editable: true)!
c.complete(c1.token, .failure(.SubmissionConflict(taskId: 640, message: "conflict")))
expect(c.taskId, 640, "the conflicting task")
expect(c.failure?.summary, "This submission already saved task #640.", "conflict text")
expect(c.locksEditing, true, "a conflict locks editing")
expect(c.canSubmit(.saveDraft, fields: fields, editable: true), false, "no resend after a conflict")
expect(c.canSubmit(.saveAndStart, fields: fields, editable: true), false, "no start after a conflict")
expect(c.canRetry(editable: true), false, "a conflict is not retried")
expect(c.submissionId, "dddddddd-dddd-4ddd-8ddd-dddddddddddd", "a conflict keeps the id")
expect(BriefSubmissionFailure(.SubmissionConflict(taskId: nil, message: "")).summary,
       "This submission already saved a different task.", "conflict without a task")

// MARK: Definitive refusals keep editing open with the same id

for (error, what) in [
    (FfiTaskSubmitError.Validation(fields: ["title": "too long"], message: "Invalid"), "validation"),
    (.RepositoryMismatch(message: "wrong repo"), "repository mismatch"),
    (.Forbidden(code: "node_access.required", message: "Needs Gateway access"), "forbidden"),
    (.Rejected(status: 500, code: nil, message: "Server error"), "rejected"),
] {
    var v = BriefSubmission(submissionId: "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee")
    let v1 = v.submit(.saveDraft, fields: fields, editable: true)!
    v.complete(v1.token, .failure(error))
    expect(v.failure, BriefSubmissionFailure(error), "\(what) is kept")
    expect(v.failure?.isDefinitiveRefusal, true, "\(what) is definitive")
    expect(v.locksEditing, false, "\(what) leaves editing open")
    expect(v.snapshot, nil, "\(what) forgets the refused snapshot")
    expect(v.canSubmit(.saveDraft, fields: edited, editable: true), true, "\(what) may be corrected and sent")
    let v2 = v.submit(.saveDraft, fields: edited, editable: true)!
    expect(v2.draft.submissionId, "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee", "\(what) keeps the id")
    expect(v2.draft.title, "Edited later", "\(what) sends the correction")
}
let validation = BriefSubmissionFailure(.Validation(fields: ["title": "too long", "brief": "empty"], message: "Invalid"))
expect(validation.fieldErrors.map(\.field), ["brief", "title"], "Hub's field errors, sorted")
expect(BriefSubmissionFailure(.Forbidden(code: "node_access.required", message: "")).summary,
       "Hub refused this request (node_access.required).", "forbidden without a message")

// A refusal of Save and start after a saved draft keeps the saved task and its snapshot.
var after = BriefSubmission()
let a1 = after.submit(.saveDraft, fields: fields, editable: true)!
after.complete(a1.token, .success(summary()))
let a2 = after.submit(.saveAndStart, fields: nil, editable: true)!
after.complete(a2.token, .failure(.Rejected(status: 409, code: "tasks.not_startable", message: "No")))
expect(after.task?.id, 812, "the saved task stays")
expect(after.snapshot, a1.draft, "its snapshot stays for Save and start")
expect(after.canSubmit(.saveAndStart, fields: nil, editable: true), true, "Save and start may be tried again")

// No answer to Save and start after a saved draft: Retry resends the same snapshot, no Discard.
var upgrade = BriefSubmission()
let g1 = upgrade.submit(.saveDraft, fields: fields, editable: true)!
upgrade.complete(g1.token, .success(summary()))
let g2 = upgrade.submit(.saveAndStart, fields: nil, editable: true)!
upgrade.complete(g2.token, .failure(.Unreachable(message: "")))
expect(upgrade.canDiscard, false, "a saved task is never discarded, even without an answer")
expect(upgrade.canSubmit(.saveAndStart, fields: nil, editable: true), false, "Retry, not a new Save and start")
let g3 = upgrade.retry(editable: true)!
expect(g3.draft, g1.draft, "the start retry resends the saved snapshot")
expect(g3.action, .saveAndStart, "the start retry repeats Save and start")
upgrade.complete(g3.token, .success(summary(started: true)))
expect(upgrade.startRequested, true, "the retried start is recorded")

// MARK: Source access recheck before navigating

let opened = BriefSourceContext(identityEpoch: 3, environmentId: "env", threadId: "t", threadOpen: true)
expect(BriefSourceCheck.recheck(opened: opened, current: opened), .allowed, "same session")
expect(BriefSourceCheck.recheck(opened: opened, current: BriefSourceContext(identityEpoch: 4, environmentId: "env", threadId: "t", threadOpen: true)),
       .staleSession, "another account or server")
expect(BriefSourceCheck.recheck(opened: opened, current: BriefSourceContext(identityEpoch: 3, environmentId: "other", threadId: "t", threadOpen: true)),
       .staleSession, "another environment")
expect(BriefSourceCheck.recheck(opened: opened, current: BriefSourceContext(identityEpoch: 3, environmentId: nil, threadId: "t", threadOpen: true)),
       .staleSession, "signed out")
expect(BriefSourceCheck.recheck(opened: opened, current: BriefSourceContext(identityEpoch: 3, environmentId: "env", threadId: "t", threadOpen: false)),
       .accessRevoked, "thread no longer open")
expect(BriefSourceCheck.allowed.notice, nil, "no notice when allowed")

if failures.isEmpty {
    print("brief-submission-check: ok")
} else {
    for failure in failures { print("FAIL: \(failure)") }
    exit(1)
}
