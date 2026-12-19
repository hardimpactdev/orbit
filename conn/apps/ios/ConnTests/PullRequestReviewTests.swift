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
}
