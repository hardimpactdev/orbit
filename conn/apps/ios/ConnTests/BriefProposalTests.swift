import XCTest
@testable import Conn

/// Accepted Orbit task brief proposals on iPhone: who may edit the preview, how the confirmed base
/// is compared, and that every check and readiness comes from Rust (`briefProposalRevalidate`).
/// The fixtures mirror `conn-ffi`'s `brief_proposal` tests.
final class BriefProposalTests: XCTestCase {
    private static let base = "adc09b33a9de0c95ed4b6efb506a56494ee1a947"
    private static let newer = "0123456789abcdef0123456789abcdef01234567"

    /// A proposal whose readiness and rendered brief Rust computed: the sheet's starting point.
    private static func proposal(baseCommit: String = base, problem: [String] = ["Proposals vanish on restart."],
                                 deliverables: [FfiBriefDeliverable]? = nil) -> FfiBriefProposal {
        let raw = FfiBriefProposal(
            contractVersion: 1, projectId: 78, projectSlug: "orbit", projectName: "Orbit",
            repo: "hardimpactdev/orbit", baseRef: "main", baseCommit: baseCommit,
            title: "Restart reconstruction", problem: problem, expectedOutcome: ["The feed rebuilds them."],
            guardrails: [FfiBriefGuardrail(kind: .mustHold, label: "Must hold", text: "Never a task.")],
            proof: nil,
            deliverables: deliverables ?? [
                .command(id: "tests", description: "Tests pass", command: "cargo test", directory: ".",
                         failsOnBase: nil, paths: ["crates"]),
                .file(id: "doc", description: "Doc", path: "docs/a.md", change: .modified),
                .review(id: "look", description: "Looks right"),
            ],
            subtasks: [], excludedChanges: ["No Hub writes."],
            readiness: FfiBriefReadiness(ready: false, issues: []), briefMarkdown: "")
        let checked = briefProposalRevalidate(original: raw, fields: briefProposalFields(proposal: raw))
        return checked.draft ?? raw
    }

    // MARK: Access

    func testOnlyTheLiveOpenThreadAtItsTailMayEdit() {
        XCTAssertEqual(BriefProposalAccess(connected: true, readingHistory: false, openThread: true), .editable)
        XCTAssertEqual(BriefProposalAccess(connected: false, readingHistory: false, openThread: true), .disconnected)
        XCTAssertEqual(BriefProposalAccess(connected: true, readingHistory: true, openThread: true), .history)
        XCTAssertEqual(BriefProposalAccess(connected: true, readingHistory: false, openThread: false), .restricted)
        XCTAssertEqual(BriefProposalAccess(connected: false, readingHistory: true, openThread: false), .restricted)
        for access in [BriefProposalAccess.disconnected, .history, .restricted] {
            XCTAssertFalse(access.canEdit)
            XCTAssertNotNil(access.notice)
        }
        XCTAssertNil(BriefProposalAccess.editable.notice)
    }

    func testReadOnlyEditorIgnoresEdits() {
        let original = Self.proposal()
        var editor = BriefProposalEditor(original: original, access: .history)
        var fields = editor.fields
        fields.title = "Changed"
        editor.update(fields)
        XCTAssertEqual(editor.fields.title, "Restart reconstruction")
        XCTAssertEqual(editor.preview, original)
        XCTAssertFalse(editor.edited)
    }

    // MARK: Base

    func testBaseIsUnverifiedWithoutALaterKnownBaseAndNeverAMismatch() {
        XCTAssertEqual(BriefProposalBaseCheck.check(proposed: Self.base, latestKnown: nil), .unverified)
        XCTAssertEqual(BriefProposalBaseCheck.check(proposed: Self.base, latestKnown: "main"), .unverified)
        XCTAssertEqual(BriefProposalBaseCheck.check(proposed: Self.base, latestKnown: Self.base.uppercased()), .unverified)
        XCTAssertEqual(BriefProposalBaseCheck.check(proposed: Self.base, latestKnown: Self.base), .matches)
        XCTAssertEqual(BriefProposalBaseCheck.check(proposed: Self.base, latestKnown: Self.newer), .changed(latest: Self.newer))
        XCTAssertTrue(BriefProposalBaseCheck.changed(latest: Self.newer).isChanged)
        XCTAssertTrue(BriefProposalBaseCheck.unverified.label.hasPrefix("Unverified"))
    }

    func testLatestKnownBaseComesFromANewerProposalForTheSameRef() {
        let old = Self.proposal()
        let new = Self.proposal(baseCommit: Self.newer)
        var otherRef = Self.proposal(baseCommit: Self.newer)
        otherRef.baseRef = "release"
        let details: [String: FfiFeedDetail] = [
            "a": .briefProposal(proposal: old), "b": .briefProposal(proposal: otherRef), "c": .briefProposal(proposal: new),
        ]
        let order = ["a", "x", "b", "c"]
        XCTAssertEqual(BriefProposalFeed.baseCheck(for: "a", orderedEntryIds: order, details: details),
                       .changed(latest: Self.newer))
        XCTAssertEqual(BriefProposalFeed.baseCheck(for: "c", orderedEntryIds: order, details: details), .unverified)
        XCTAssertEqual(BriefProposalFeed.baseCheck(for: "b", orderedEntryIds: order, details: details), .unverified)
        XCTAssertEqual(BriefProposalFeed.baseCheck(for: "x", orderedEntryIds: order, details: details), .unverified)
    }

    // MARK: Editing through Rust

    func testEditKeepsTheConfirmedBaseAndRecomputesTheBrief() {
        let original = Self.proposal()
        XCTAssertTrue(original.readiness.ready, "\(original.readiness.issues)")
        var editor = BriefProposalEditor(original: original, access: .editable)
        XCTAssertEqual(editor.fields.guardrails, "Must hold: Never a task.")
        var fields = editor.fields
        fields.title = "Rebuild proposals"
        fields.proof = "Open the app"
        editor.update(fields)
        XCTAssertTrue(editor.edited)
        XCTAssertTrue(editor.errors.isEmpty)
        XCTAssertEqual(editor.preview.title, "Rebuild proposals")
        XCTAssertEqual(editor.preview.baseCommit, Self.base)
        XCTAssertEqual(editor.preview.baseRef, "main")
        XCTAssertEqual(editor.preview.deliverables, original.deliverables)
        XCTAssertTrue(editor.preview.briefMarkdown.contains("Open the app"))
        XCTAssertEqual(editor.original, original, "the feed's proposal never changes")
    }

    func testMalformedEditKeepsTheLastValidPreviewWithFieldErrors() {
        let original = Self.proposal()
        var editor = BriefProposalEditor(original: original, access: .editable)
        var fields = editor.fields
        fields.guardrails = "Never a task."
        editor.update(fields)
        XCTAssertEqual(editor.preview, original)
        XCTAssertFalse(editor.errors(for: "guardrails").isEmpty)
        XCTAssertTrue(editor.otherErrors.isEmpty)
    }

    func testIncompleteProposalIsShownWithItsIssues() {
        let incomplete = Self.proposal(problem: [], deliverables: [.review(id: "look", description: "Looks right")])
        XCTAssertFalse(incomplete.readiness.ready)
        XCTAssertFalse(incomplete.readiness.issues.isEmpty)
        let editor = BriefProposalEditor(original: incomplete, access: .editable)
        XCTAssertEqual(editor.readiness, incomplete.readiness)
        XCTAssertTrue(BriefProposalText.readiness(incomplete.readiness).contains("before todo"))
    }

    // MARK: Text

    func testDeliverablesAreDescribedNotRun() {
        let command = BriefProposalText.deliverable(.command(id: "t", description: "Tests", command: "cargo test",
                                                             directory: ".", failsOnBase: true, paths: ["crates"]))
        XCTAssertEqual(command.kind, "Command")
        XCTAssertEqual(command.detail, "cargo test in . · paths: crates · fails on base")
        let file = BriefProposalText.deliverable(.file(id: "d", description: "Doc", path: "a.md", change: .created))
        XCTAssertEqual(file.detail, "a.md (created)")
        XCTAssertEqual(BriefProposalText.project(Self.proposal()), "Orbit (orbit, #78)")
        XCTAssertEqual(BriefProposalText.scope(Self.proposal()), "3 deliverables")
    }

    // MARK: Save draft and Save and start (CoreStore with a fake Hub)

    private static let key = BriefSubmissionKey(identityEpoch: 0, environmentId: "env-1", threadId: "thread-1", proposalId: "p1")

    private static func task(id: Int64 = 812, started: Bool = false, issues: [FfiTaskReadinessIssue] = []) -> FfiTaskSummary {
        FfiTaskSummary(
            id: id, title: "Restart reconstruction", status: .backlog, statusText: "Backlog", lane: .backlog, label: nil,
            labelTone: nil, cardDetail: "", instanceId: nil, needsAttention: false, attention: nil,
            todoReadiness: FfiTaskTodoReadiness(ready: issues.isEmpty, issues: issues),
            startWaiting: started ? FfiTaskStartWaiting(code: "instance", message: "Waiting for an Instance", since: nil, position: 1) : nil,
            startRequestedAt: started ? "2026-12-19T10:00:00Z" : nil, hub: nil,
            project: FfiTaskProject(id: 78, slug: "orbit", name: "Orbit", code: nil), workspace: nil,
            environment: .notStarted, pullRequest: nil,
            subtaskCounts: FfiSubtaskCounts(total: 0, todo: 0, running: 0, completed: 0, failed: 0, cancelled: 0),
            createdAt: "2026-12-19T10:00:00Z", updatedAt: "2026-12-19T10:00:00Z", lastActivityAt: nil)
    }

    /// Stands in for `OrbitCore.saveTaskDraft` / `saveAndStartTask`: records every request and
    /// holds each until the test answers it.
    @MainActor
    private final class FakeHub {
        var sent: [(action: BriefSubmitAction, draft: FfiTaskDraftSubmission)] = []
        private var waiting: [CheckedContinuation<FfiTaskSummary, Error>] = []

        func install(on store: CoreStore) {
            store.sendTaskDraft = { [unowned self] action, draft in
                self.sent.append((action, draft))
                return try await withCheckedThrowingContinuation { self.waiting.append($0) }
            }
        }

        func answer(_ result: Result<FfiTaskSummary, FfiTaskSubmitError>) {
            let next = waiting.removeFirst()
            switch result {
            case let .success(task): next.resume(returning: task)
            case let .failure(error): next.resume(throwing: error)
            }
        }
    }

    @MainActor
    private func makeStore() -> (CoreStore, FakeHub) {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        let hub = FakeHub()
        hub.install(on: store)
        return (store, hub)
    }

    @MainActor
    private func answer(_ hub: FakeHub, _ store: CoreStore, _ result: Result<FfiTaskSummary, FfiTaskSubmitError>) async throws {
        hub.answer(result)
        try await waitUntil("the answer") { !store.briefSubmission(Self.key).isInFlight }
    }

    @MainActor
    private func editor() -> BriefProposalEditor { BriefProposalEditor(original: Self.proposal(), access: .editable) }

    @MainActor
    func testSaveDraftSendsOnlyAcceptedFieldsWithoutASourceLink() async throws {
        let (store, hub) = makeStore()
        var editor = editor()
        var fields = editor.fields
        fields.title = "Rebuild proposals"
        editor.update(fields)
        store.submitBrief(.saveDraft, key: Self.key, fields: editor.submissionFields, editable: true)
        try await waitUntil("the request") { hub.sent.count == 1 }
        let draft = hub.sent[0].draft
        XCTAssertEqual(hub.sent[0].action, .saveDraft)
        XCTAssertEqual(draft.projectId, 78)
        XCTAssertEqual(draft.title, "Rebuild proposals")
        XCTAssertEqual(draft.brief, editor.preview.briefMarkdown)
        XCTAssertEqual(draft.status, "backlog")
        XCTAssertNil(draft.sourceLink)
        XCTAssertEqual(draft.repo, "hardimpactdev/orbit")
        XCTAssertEqual(draft.baseRef, "main")
        XCTAssertEqual(draft.baseCommit, Self.base)
        XCTAssertEqual(draft.excludedChanges, ["No Hub writes."])
        XCTAssertNotNil(UUID(uuidString: try XCTUnwrap(draft.submissionId)))
        try await answer(hub, store, .success(Self.task()))
        let s = store.briefSubmission(Self.key)
        XCTAssertEqual(s.task?.id, 812)
        XCTAssertTrue(s.locksEditing, "a confirmed save locks the editor")
        XCTAssertEqual(BriefSubmissionText.status(try XCTUnwrap(s.task)), "Backlog · Draft")
    }

    @MainActor
    func testSaveThenSaveAndStartReplaysOneSubmissionOntoTheSameTask() async throws {
        let (store, hub) = makeStore()
        let fields = editor().submissionFields
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        try await waitUntil("save") { hub.sent.count == 1 }
        try await answer(hub, store, .success(Self.task()))
        store.submitBrief(.saveAndStart, key: Self.key, fields: nil, editable: true)
        try await waitUntil("start") { hub.sent.count == 2 }
        XCTAssertEqual(hub.sent[1].action, .saveAndStart)
        XCTAssertEqual(hub.sent[1].draft, hub.sent[0].draft, "the exact snapshot, one submission id")
        let issue = FfiTaskReadinessIssue(code: "proof.missing", message: "Add a proof")
        try await answer(hub, store, .success(Self.task(started: true, issues: [issue])))
        let s = store.briefSubmission(Self.key)
        XCTAssertTrue(s.startRequested)
        XCTAssertEqual(s.task?.todoReadiness?.issues, [issue])
        XCTAssertEqual(BriefSubmissionText.hubReadiness(s.task?.todoReadiness), "Hub: 1 issue before todo")
        store.submitBrief(.saveAndStart, key: Self.key, fields: fields, editable: true)
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        XCTAssertEqual(hub.sent.count, 2, "a recorded start completes both actions")
    }

    @MainActor
    func testADoubleTapSendsOneRequest() async throws {
        let (store, hub) = makeStore()
        let fields = editor().submissionFields
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        store.submitBrief(.saveAndStart, key: Self.key, fields: fields, editable: true)
        try await waitUntil("the request") { hub.sent.count == 1 }
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertEqual(hub.sent.count, 1)
        XCTAssertTrue(store.briefSubmission(Self.key).isInFlight)
        try await answer(hub, store, .success(Self.task()))
    }

    @MainActor
    func testNoAnswerLocksUntilRetryAndOnlyDiscardMintsANewId() async throws {
        let (store, hub) = makeStore()
        let fields = editor().submissionFields
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        try await waitUntil("send") { hub.sent.count == 1 }
        try await answer(hub, store, .failure(.Unreachable(message: "timed out")))
        var s = store.briefSubmission(Self.key)
        XCTAssertTrue(s.isAmbiguous)
        XCTAssertTrue(s.locksEditing)
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        XCTAssertEqual(hub.sent.count, 1, "no new submission while Hub may hold one")
        store.retryBrief(key: Self.key, editable: true)
        try await waitUntil("retry") { hub.sent.count == 2 }
        XCTAssertEqual(hub.sent[1].draft, hub.sent[0].draft, "Retry resends the exact snapshot")
        try await answer(hub, store, .failure(.Unreachable(message: "again")))
        let firstId = hub.sent[0].draft.submissionId
        store.discardBrief(key: Self.key)
        s = store.briefSubmission(Self.key)
        XCTAssertFalse(s.locksEditing)
        XCTAssertNotEqual(s.submissionId, firstId)
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        try await waitUntil("fresh") { hub.sent.count == 3 }
        XCTAssertEqual(hub.sent[2].draft.submissionId, s.submissionId)
        try await answer(hub, store, .success(Self.task()))
    }

    @MainActor
    func testConflictNamesTheTaskAndNeverResends() async throws {
        let (store, hub) = makeStore()
        let fields = editor().submissionFields
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        try await waitUntil("send") { hub.sent.count == 1 }
        try await answer(hub, store, .failure(.SubmissionConflict(taskId: 640, message: "conflict")))
        let s = store.briefSubmission(Self.key)
        XCTAssertEqual(s.taskId, 640)
        XCTAssertEqual(s.submissionId, hub.sent[0].draft.submissionId)
        store.submitBrief(.saveDraft, key: Self.key, fields: fields, editable: true)
        store.retryBrief(key: Self.key, editable: true)
        XCTAssertEqual(hub.sent.count, 1, "no duplicate task")
    }

    @MainActor
    func testDefinitiveRefusalsKeepTheEditorOpen() async throws {
        let refusals: [FfiTaskSubmitError] = [
            .Validation(fields: ["title": "too long"], message: "Invalid"), .RepositoryMismatch(message: "wrong repo"),
            .Forbidden(code: "node_access.required", message: "Needs Gateway access"),
            .Rejected(status: 500, code: nil, message: "Server error"),
        ]
        for refusal in refusals {
            let (store, hub) = makeStore()
            store.submitBrief(.saveDraft, key: Self.key, fields: editor().submissionFields, editable: true)
            try await waitUntil("send") { hub.sent.count == 1 }
            try await answer(hub, store, .failure(refusal))
            let s = store.briefSubmission(Self.key)
            XCTAssertEqual(s.failure, BriefSubmissionFailure(refusal))
            XCTAssertFalse(s.locksEditing, "\(refusal)")
            XCTAssertTrue(s.canSubmit(.saveDraft, fields: editor().submissionFields, editable: true))
        }
    }

    @MainActor
    func testFieldErrorsAndReadOnlyViewsSendNothing() async throws {
        let (store, hub) = makeStore()
        var broken = editor()
        var fields = broken.fields
        fields.guardrails = "Never a task."
        broken.update(fields)
        XCTAssertNil(broken.submissionFields, "a refused edit is never sent as its last valid draft")
        store.submitBrief(.saveDraft, key: Self.key, fields: broken.submissionFields, editable: true)
        store.submitBrief(.saveAndStart, key: Self.key, fields: editor().submissionFields, editable: false)
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertTrue(hub.sent.isEmpty)
    }

    @MainActor
    func testSignOutDropsAnAnswerStillInFlight() async throws {
        let (store, hub) = makeStore()
        store.submitBrief(.saveDraft, key: Self.key, fields: editor().submissionFields, editable: true)
        try await waitUntil("send") { hub.sent.count == 1 }
        store.disconnect()
        hub.answer(.success(Self.task()))
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertTrue(store.briefSubmissions.isEmpty, "the old session's answer is dropped")
        XCTAssertNil(store.briefSubmission(Self.key).task)
    }

    @MainActor
    func testNavigationRechecksTheSourceSession() {
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true)
        let opened = BriefSourceContext(identityEpoch: store.identityEpoch, environmentId: "env-1", threadId: "thread-1", threadOpen: true)
        // This store has no environment and no open thread: the sheet's session has ended.
        XCTAssertEqual(BriefSourceCheck.recheck(opened: opened, current: store.briefSourceContext(threadId: "thread-1")), .staleSession)
        XCTAssertNil(store.briefSubmissionKey(threadId: "thread-1", proposalId: "p1"), "no environment, no submission")
        let closed = BriefSourceContext(identityEpoch: opened.identityEpoch, environmentId: "env-1", threadId: "thread-1", threadOpen: false)
        XCTAssertEqual(BriefSourceCheck.recheck(opened: opened, current: closed), .accessRevoked)
        XCTAssertEqual(BriefSourceCheck.recheck(opened: opened, current: opened), .allowed)
    }
}
