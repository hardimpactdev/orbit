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
}
