import XCTest
@testable import Conn

/// The iPhone pull request review binds every diff page and comment to one exact comparison,
/// and places comments only through the shared Rust coordinate mapper.
final class PullRequestReviewTests: XCTestCase {
    private let base = String(repeating: "1", count: 40)
    private let head = String(repeating: "2", count: 40)
    private let patch = """
    diff --git a/src/old.rs b/src/new.rs
    similarity index 90%
    rename from src/old.rs
    rename to src/new.rs
    --- a/src/old.rs
    +++ b/src/new.rs
    @@ -1,4 +1,4 @@
     fn a() {}
    -fn b() {}
    +fn c() {}
     fn d() {}
     fn e() {}

    """

    private func page(base: String?, head: String?, patch: String? = nil, cursor: String? = nil) throws -> PullRequestDiffPage {
        var object: [String: Any] = ["patch": patch ?? self.patch, "truncated": false]
        object["nextCursor"] = cursor
        object["baseSha"] = base
        object["headSha"] = head
        return try JSONDecoder().decode(PullRequestDiffPage.self, from: JSONSerialization.data(withJSONObject: object))
    }

    private var revision: PullRequestRevision { PullRequestRevision(baseSha: base, headSha: head)! }

    func testRevisionNeedsFullLowercaseHexPair() {
        XCTAssertNotNil(PullRequestRevision(baseSha: base, headSha: String(repeating: "a", count: 64)))
        XCTAssertNil(PullRequestRevision(baseSha: base, headSha: nil))
        XCTAssertNil(PullRequestRevision(baseSha: nil, headSha: head))
        XCTAssertNil(PullRequestRevision(baseSha: base, headSha: String(head.prefix(7))))
        XCTAssertNil(PullRequestRevision(baseSha: base, headSha: head + "2"))
        XCTAssertNil(PullRequestRevision(baseSha: base.uppercased().replacingOccurrences(of: "1", with: "A"), headSha: head))
        XCTAssertNil(PullRequestRevision(baseSha: base, headSha: String(repeating: "g", count: 40)))
    }

    func testDiffPagesOnOneRevisionAssemble() throws {
        let diff = try PullRequestDiff.assemble([try page(base: base, head: head)], revision: revision)
        XCTAssertEqual(diff.revision, revision)
        XCTAssertEqual(diff.files.map(\.patch.newPath), ["src/new.rs"])
        XCTAssertEqual(diff.files.map(\.patch.oldPath), ["src/old.rs"])
        XCTAssertEqual(diff.files.first?.revision, revision)
        XCTAssertEqual(diff.files.first?.source.revision.headSha, head)
    }

    func testDiffPagesOnMixedRevisionsAreRefused() throws {
        let moved = String(repeating: "3", count: 40)
        let pages = [try page(base: base, head: head, cursor: "next"), try page(base: base, head: moved, patch: "")]
        XCTAssertThrowsError(try PullRequestDiff.assemble(pages, revision: revision)) {
            XCTAssertEqual($0 as? PullRequestReviewError, .mixedRevisions)
        }
        XCTAssertThrowsError(try PullRequestDiff.assemble([try page(base: nil, head: nil)], revision: revision)) {
            XCTAssertEqual($0 as? PullRequestReviewError, .mixedRevisions)
        }
    }

    func testCommentDraftComesFromSharedCoordinates() throws {
        let file = try XCTUnwrap(PullRequestDiff.assemble([try page(base: base, head: head)], revision: revision).files.first)
        let added = try XCTUnwrap(file.patch.lines.first { $0.marker == "+" })
        let draft = try PullRequestReviewComment.draft(file: file, line: added, side: nil, body: "Nice")
        XCTAssertEqual(draft["path"] as? String, "src/new.rs")
        XCTAssertEqual(draft["oldPath"] as? String, "src/old.rs")
        let position = try XCTUnwrap(draft["position"] as? [String: Any])
        XCTAssertEqual(position["kind"] as? String, "added")
        XCTAssertEqual(position["newLine"] as? Int, 2)

        let context = try XCTUnwrap(file.patch.lines.first { $0.marker == " " })
        XCTAssertThrowsError(try PullRequestReviewComment.draft(file: file, line: context, side: nil, body: "?")) {
            guard case .MissingSide = $0 as? FfiReviewCoordinateRefusal else { return XCTFail("\($0)") }
        }
        let left = try PullRequestReviewComment.draft(file: file, line: context, side: .left, body: "?")
        XCTAssertEqual((left["position"] as? [String: Any])?["side"] as? String, "left")
    }

    // MARK: Panel handoff payload

    private func handoff(_ overrides: [String: Any] = [:], removing: [String] = []) -> [String: Any] {
        var message: [String: Any] = [
            "action": "openPullRequestCode", "repository": "acme/widgets", "number": 7,
            "baseSha": base, "headSha": head,
        ]
        for (key, value) in overrides { message[key] = value }
        for key in removing { message[key] = nil }
        return message
    }

    func testHandoffAcceptsTheCanonicalPayload() throws {
        let minimal = try PullRequestCodeHandoff.parse(handoff())
        XCTAssertEqual(minimal.repository, "acme/widgets")
        XCTAssertEqual(minimal.number, 7)
        XCTAssertEqual(minimal.revision, revision)
        XCTAssertNil(minimal.environmentId)
        XCTAssertNil(minimal.path)

        let full = try PullRequestCodeHandoff.parse(handoff([
            "environmentId": "env-1", "host": "github.com", "expectedAccountId": "583231",
            "path": "src/new.rs", "oldPath": "src/old.rs", "line": 3, "side": "left", "scrollTop": 12.5,
        ]))
        XCTAssertEqual(full.environmentId, "env-1")
        XCTAssertEqual(full.host, "github.com")
        XCTAssertEqual(full.expectedAccountId, "583231")
        XCTAssertEqual(full.oldPath, "src/old.rs")
        XCTAssertEqual(full.line, 3)
        XCTAssertEqual(full.side, .left)
        XCTAssertEqual(full.scrollTop, 12.5)
        XCTAssertTrue(PullRequestCodeHandoff.isHandoff(handoff()))
        XCTAssertFalse(PullRequestCodeHandoff.isHandoff(["method": "GET", "url": "/x"]))
    }

    /// `expectedAccountId` is the `PullRequestRef` field (the GitHub user id), carried with `host`
    /// into every Station read and the review write so Station's routed-identity check runs.
    func testHandoffAccountGoesIntoTheStationReference() throws {
        let handoff = try PullRequestCodeHandoff.parse(handoff(["host": "github.com", "expectedAccountId": "583231"]))
        let reference = StationPullRequest.reference(projectId: "p1", host: try XCTUnwrap(handoff.host),
                                                     repository: handoff.repository, number: handoff.number,
                                                     expectedAccountId: handoff.expectedAccountId)
        XCTAssertEqual(reference["expectedAccountId"] as? String, "583231")
        XCTAssertEqual(reference["host"] as? String, "github.com")
        XCTAssertEqual(reference["number"] as? Int, 7)
        let unpinned = StationPullRequest.reference(projectId: "p1", host: "github.com", repository: "acme/widgets",
                                                    number: 7, expectedAccountId: nil)
        XCTAssertNil(unpinned["expectedAccountId"])
        // Station reads and writes the same reference, with the comparison merged in.
        let submit = reference.merging(revision.payload) { _, pinned in pinned }
        XCTAssertEqual(submit["expectedAccountId"] as? String, "583231")
        XCTAssertEqual(submit["headSha"] as? String, head)
    }

    func testHandoffRefusesAnythingButTheExactSchema() {
        let bad: [(String, [String: Any])] = [
            ("other action", handoff(["action": "openPullRequest"])),
            ("unknown key", handoff(["token": "x"])),
            ("no repository", handoff(removing: ["repository"])),
            ("repository shape", handoff(["repository": "acme"])),
            ("repository traversal", handoff(["repository": "../widgets"])),
            ("zero number", handoff(["number": 0])),
            ("fractional number", handoff(["number": 1.5])),
            ("string number", handoff(["number": "7"])),
            ("boolean number", handoff(["number": true])),
            ("no base", handoff(removing: ["baseSha"])),
            ("no head", handoff(removing: ["headSha"])),
            ("short head", handoff(["headSha": String(head.prefix(12))])),
            ("upper-case base", handoff(["baseSha": String(repeating: "A", count: 40)])),
            ("41 characters", handoff(["headSha": head + "2"])),
            ("non-hex", handoff(["baseSha": String(repeating: "z", count: 40)])),
            ("numeric sha", handoff(["baseSha": 1])),
            ("zero line", handoff(["path": "a", "line": 0])),
            ("line without path", handoff(["line": 3])),
            ("side value", handoff(["path": "a", "side": "both"])),
            ("empty path", handoff(["path": " "])),
            ("negative scroll", handoff(["scrollTop": -1])),
            ("environment type", handoff(["environmentId": 3])),
        ]
        for (name, message) in bad {
            XCTAssertThrowsError(try PullRequestCodeHandoff.parse(message), name)
        }
        XCTAssertThrowsError(try PullRequestCodeHandoff.parse("text"))
    }

    // MARK: Drafts

    private func key(_ revision: PullRequestRevision? = nil, account: String? = "user-1") -> PullRequestReviewKey {
        PullRequestReviewKey(account: account, environment: "env-1", host: "github.com",
                             repository: "Acme/Widgets", number: 7, revision: revision ?? self.revision)
    }

    private func file() throws -> PullRequestFileChange {
        try XCTUnwrap(PullRequestDiff.assemble([try page(base: base, head: head)], revision: revision).files.first)
    }

    private func comment(_ body: String = "Nice") throws -> PullRequestDraftComment {
        let file = try file()
        return try PullRequestReviewComment.comment(file: file, line: try XCTUnwrap(file.patch.lines.first { $0.marker == "+" }),
                                                    side: nil, body: body)
    }

    @MainActor
    func testDraftsAreKeyedByAccountEnvironmentPullRequestAndBothRevisions() throws {
        let drafts = PullRequestReviewDrafts(defaults: nil)
        drafts.add(try comment(), to: key())
        XCTAssertEqual(drafts.comments(for: key()).count, 1)
        XCTAssertEqual(key(), PullRequestReviewKey(account: "user-1", environment: "env-1", host: "GitHub.com",
                                                   repository: "acme/widgets", number: 7, revision: revision))
        let movedHead = PullRequestRevision(baseSha: base, headSha: String(repeating: "3", count: 40))!
        let movedBase = PullRequestRevision(baseSha: String(repeating: "4", count: 40), headSha: head)!
        XCTAssertTrue(drafts.comments(for: key(movedHead)).isEmpty)
        XCTAssertTrue(drafts.comments(for: key(movedBase)).isEmpty)
        XCTAssertTrue(drafts.comments(for: key(account: "user-2")).isEmpty)
        XCTAssertEqual(drafts.stale(for: key(movedHead)), [key()])
        XCTAssertEqual(drafts.stale(for: key(movedBase)), [key()])
        XCTAssertEqual(drafts.notes(for: key(), path: "src/new.rs"), ["right2": ["Draft: Nice"]])
        XCTAssertEqual(drafts.notes(for: key(), path: "src/old.rs"), ["right2": ["Draft: Nice"]])
    }

    @MainActor
    func testSubmissionIsBlockedWhenBaseOrHeadMovedAndKeepsDrafts() async throws {
        let drafts = PullRequestReviewDrafts(defaults: nil)
        drafts.add(try comment(), to: key())
        var sent = 0
        for moved in [PullRequestRevision(baseSha: base, headSha: String(repeating: "3", count: 40))!,
                      PullRequestRevision(baseSha: String(repeating: "4", count: 40), headSha: head)!] {
            do {
                try await drafts.submit(key(), current: moved, verdict: "comment", body: "") { _ in sent += 1 }
                XCTFail("a moved pull request accepted the review")
            } catch {
                XCTAssertEqual(error as? PullRequestReviewError, .moved)
            }
        }
        do {
            try await drafts.submit(key(), current: nil, verdict: "comment", body: "") { _ in sent += 1 }
            XCTFail("an unpinned pull request accepted the review")
        } catch { XCTAssertEqual(error as? PullRequestReviewError, .unpinned) }
        XCTAssertEqual(sent, 0)
        XCTAssertEqual(drafts.comments(for: key()).count, 1, "drafts are never moved or dropped")
    }

    @MainActor
    func testFailedSubmissionKeepsDraftsAndConfirmedSubmissionClearsThem() async throws {
        struct Refused: Error {}
        let drafts = PullRequestReviewDrafts(defaults: nil)
        drafts.add(try comment("one"), to: key())
        drafts.add(try comment("two"), to: key())
        do {
            try await drafts.submit(key(), current: revision, verdict: "request-changes", body: "Fix") { _ in throw Refused() }
            XCTFail("a refused submission succeeded")
        } catch { XCTAssertTrue(error is Refused) }
        XCTAssertEqual(drafts.comments(for: key()).map(\.body), ["one", "two"])

        var payload: [[String: Any]] = []
        try await drafts.submit(key(), current: revision, verdict: "request-changes", body: "Fix") { payload = $0 }
        XCTAssertEqual(payload.count, 2)
        XCTAssertEqual(payload.first?["path"] as? String, "src/new.rs")
        XCTAssertEqual(payload.first?["oldPath"] as? String, "src/old.rs")
        XCTAssertEqual((payload.first?["position"] as? [String: Any])?["newLine"] as? Int, 2)
        XCTAssertTrue(drafts.comments(for: key()).isEmpty)

        do {
            try await drafts.submit(key(), current: revision, verdict: "comment", body: " ") { _ in }
            XCTFail("an empty comment review was sent")
        } catch { XCTAssertEqual(error as? PullRequestReviewError, .empty) }
        try await drafts.submit(key(), current: revision, verdict: "approve", body: "") { XCTAssertTrue($0.isEmpty) }
    }

    @MainActor
    func testDraftsPersistAndGoOnlyOnExplicitDiscard() throws {
        let suite = "PullRequestReviewTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let first = PullRequestReviewDrafts(defaults: defaults)
        first.add(try comment(), to: key())
        let relaunched = PullRequestReviewDrafts(defaults: defaults)
        XCTAssertEqual(relaunched.comments(for: key()), first.comments(for: key()))
        relaunched.discard(key())
        XCTAssertTrue(PullRequestReviewDrafts(defaults: defaults).comments(for: key()).isEmpty)
    }

    func testContextCommentKeepsItsChosenSide() throws {
        let file = try file()
        let context = try XCTUnwrap(file.patch.lines.first { $0.marker == " " })
        let right = try PullRequestReviewComment.comment(file: file, line: context, side: .right, body: "?")
        XCTAssertEqual(right.position.kind, .context)
        XCTAssertEqual(right.position.side, "right")
        XCTAssertEqual(right.position.anchor, "right1")
        let left = try PullRequestReviewComment.comment(file: file, line: context, side: .left, body: "?")
        XCTAssertEqual(left.position.anchor, "left1")
    }
}
