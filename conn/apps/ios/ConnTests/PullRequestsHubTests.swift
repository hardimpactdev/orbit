import XCTest
@testable import Conn

/// The Pull requests page reads and writes through Hub only. The fixtures are synthetic Hub replies
/// in the shapes of `contracts/github-pr/src/wire.rs` and `gateway-projects`' pull request views.
@MainActor
final class PullRequestsHubTests: XCTestCase {
    private static func entry(_ number: Int, checks: String? = "passing", slug: String = "shop") -> String {
        """
        {"projectId":"7","projectSlug":"\(slug)","projectTitle":"Shop","projectCode":"SHO","repositoryId":1,
         "host":"github.com","repository":"acme/shop","number":\(number),"title":"Change \(number)",
         "url":"https://github.com/acme/shop/pull/\(number)","state":"open","isDraft":false,
         "headBranch":"feature-\(number)","headSha":"\(String(repeating: "a", count: 40))","baseBranch":"main",
         "author":{"login":"octo"},"labels":[{"name":"ui"}],"requestedReviewers":[],"requestedTeams":[],
         "checksState":\(checks.map { "\"\($0)\"" } ?? "null"),"additions":12,"deletions":3,"changedFiles":2,
         "commentCount":0,"linkedTaskIds":[],"viewerReviewRequested":false,
         "createdAt":"2026-12-20T10:00:00Z","updatedAt":"2026-12-21T10:00:00Z","syncedAt":"2026-12-21T10:01:00Z"}
        """
    }

    private static func page(_ numbers: [Int], next: String?, notice: String? = nil) throws -> HubPullRequestPage {
        let raw = """
        {"entries":[\(numbers.map { entry($0) }.joined(separator: ","))],"truncated":\(next != nil),
         \(next.map { "\"nextCursor\":\"\($0)\"," } ?? "")"viewerLogin":"octo","canWrite":true,
         "sync":{"trackedProjects":1,"syncedProjects":1,"degraded":false\(notice.map { ",\"notice\":\"\($0)\"" } ?? "")}}
        """
        return try HubPullRequestPage.decode(raw)
    }

    private struct HubFailure: LocalizedError {
        let message: String
        var errorDescription: String? { message }
    }

    // MARK: List

    func testDecodesHubListPage() throws {
        let page = try Self.page([41, 42], next: "2", notice: "Hub is still syncing 1 project.")
        XCTAssertEqual(page.entries.map(\.number), [41, 42])
        XCTAssertEqual(page.nextCursor, "2")
        XCTAssertTrue(page.truncated)
        XCTAssertEqual(page.sync?.notice, "Hub is still syncing 1 project.")
        let row = try XCTUnwrap(page.entries.first)
        XCTAssertEqual(row.projectSlug, "shop")
        XCTAssertEqual(row.additions, 12)
        XCTAssertEqual(row.deletions, 3)
        XCTAssertEqual(row.status, "Checks passed")
        XCTAssertEqual(row.author?.login, "octo")
    }

    func testFollowsNextCursorAcrossPagesWithoutDuplicates() async throws {
        let pages: [String?: HubPullRequestPage] = [
            nil: try Self.page([1, 2], next: "p2"),
            "p2": try Self.page([2, 3], next: "p3"),
            "p3": try Self.page([4], next: nil),
        ]
        var asked: [String?] = []
        let model = WorkspacePullRequests()
        await model.load { cursor in
            asked.append(cursor)
            return try XCTUnwrap(pages[cursor])
        }
        XCTAssertEqual(asked, [nil, "p2", "p3"])
        XCTAssertEqual(model.rows.map(\.number), [1, 2, 3, 4])
        XCTAssertNil(model.failure)
        XCTAssertFalse(model.loading)
    }

    func testFailedReadShowsItsErrorInsteadOfTheEmptyState() async {
        let model = WorkspacePullRequests()
        await model.load { _ in throw HubFailure(message: "Hub refused the request (403).") }
        XCTAssertEqual(model.failure, "Hub refused the request (403).")
        XCTAssertFalse(model.loading)
        XCTAssertTrue(model.rows.isEmpty)
        XCTAssertFalse(model.showsEmptyState(query: ""), "A failed read must not say No pull requests")

        await model.load { _ in try Self.page([], next: nil) }
        XCTAssertNil(model.failure)
        XCTAssertTrue(model.showsEmptyState(query: ""))
    }

    func testFailedRefreshKeepsTheRowsOnScreen() async throws {
        let model = WorkspacePullRequests()
        let first = try Self.page([7, 8], next: nil)
        await model.load { _ in first }
        XCTAssertEqual(model.rows.map(\.number), [7, 8])

        await model.load { _ in throw HubFailure(message: "Hub is unreachable.") }
        XCTAssertEqual(model.rows.map(\.number), [7, 8])
        XCTAssertEqual(model.failure, "Hub is unreachable.")
        XCTAssertFalse(model.showsEmptyState(query: ""))
    }

    func testOlderReadNeverOverwritesANewerOne() async throws {
        let model = WorkspacePullRequests()
        let gate = Gate()
        let older = try Self.page([1], next: nil)
        let newer = try Self.page([2], next: nil)
        let slow = Task { @MainActor in
            await model.load { _ in
                await gate.wait()
                return older
            }
        }
        while !gate.isWaiting { await Task.yield() }
        await model.load { _ in newer }
        XCTAssertEqual(model.rows.map(\.number), [2])

        gate.open()
        await slow.value
        XCTAssertEqual(model.rows.map(\.number), [2])
        XCTAssertFalse(model.loading)

        // A stale failure is dropped too.
        let failing = Task { @MainActor in
            await model.load { _ in
                await gate.wait()
                throw HubFailure(message: "stale")
            }
        }
        while !gate.isWaiting { await Task.yield() }
        await model.load { _ in newer }
        gate.open()
        await failing.value
        XCTAssertNil(model.failure)
        XCTAssertEqual(model.rows.map(\.number), [2])
    }

    // MARK: Record views

    func testDecodesDetailActivityAndDiffViews() throws {
        let head = String(repeating: "b", count: 40)
        let detail = try HubPullRequestView<PullRequestRecord.Detail>.decode("""
        {"projectSlug":"shop","projectId":"7","host":"github.com","repository":"acme/shop","number":42,
         "view":"detail","canWrite":true,"data":{"title":"Change 42","body":"Body","additions":12,"deletions":3,
         "changedFiles":2,"headSha":"\(head)","baseSha":null,
         "checks":[{"name":"build","status":"success","description":null,"startedAt":"2026-12-21T10:00:00Z",
                    "completedAt":"2026-12-21T10:02:00Z"},{"name":"lint","status":"pending","description":null}],
         "capabilities":{"diff":true,"review":{"inlineComment":true,"verdicts":["comment","approve","request-changes"]}},
         "viewerPermissions":{"comment":true,"verdicts":["comment","approve"]}}}
        """)
        XCTAssertEqual(detail.headSha, head)
        XCTAssertEqual(detail.checks.map(\.indicator), [.passed, .queued])
        XCTAssertEqual(detail.viewerPermissions.verdicts, ["comment", "approve"])
        XCTAssertTrue(detail.capabilities.diff)

        let activity = try HubPullRequestView<PullRequestRecord.Activity>.decode("""
        {"projectSlug":"shop","projectId":"7","host":"github.com","repository":"acme/shop","number":42,
         "view":"activity","canWrite":true,"data":{"author":{"login":"octo"},"commentCount":2,
         "comments":[{"id":"c1","kind":"comment","body":"Looks good","createdAt":"2026-12-21T11:00:00Z"}],
         "reviewThreads":[{"id":"t1","path":"src/app.ts","line":4,"side":"right","isResolved":false,
           "isOutdated":false,"comments":[{"id":"c2","body":"Nit","createdAt":"2026-12-21T11:05:00Z"}],"commentCount":1}],
         "commits":[{"oid":"\(head)","messageHeadline":"Add change","committedDate":"2026-12-21T09:00:00Z","authors":[]}]}}
        """)
        XCTAssertEqual(activity.comments.map(\.body), ["Looks good"])
        XCTAssertEqual(activity.reviewThreads.first?.side, "right")
        XCTAssertEqual(activity.reviewThreads.first?.line, 4)
        XCTAssertEqual(activity.commits.map(\.oid), [head])

        let diff = try HubPullRequestView<PullRequestRecord.DiffPage>.decode("""
        {"projectSlug":"shop","projectId":"7","host":"github.com","repository":"acme/shop","number":42,
         "view":"diff","canWrite":false,"data":{"patch":"diff --git a/a.txt b/a.txt\\n","truncated":true,
         "nextCursor":"2","omittedFileStats":[{"path":"big.bin","additions":0,"deletions":0}]}}
        """)
        XCTAssertEqual(diff.nextCursor, "2")
        XCTAssertTrue(diff.truncated)
        XCTAssertEqual(diff.omittedFileStats?.map(\.path), ["big.bin"])
        XCTAssertNil(diff.withheldFilesReadable)
    }

    func testThreadLinkedPullRequestLooksUpItsProject() async throws {
        let linked = PullRequestRow(
            projectId: "conn-project", projectTitle: "", host: "github.com", repository: "acme/shop",
            title: "Change 42", url: "https://github.com/acme/shop/pull/42", headBranch: "feature", baseBranch: "main",
            projectSlug: nil, number: 42, isDraft: false, additions: nil, deletions: nil,
            author: nil, labels: nil, checksState: nil, updatedAt: nil)
        var lookups = 0
        let looked = try await HubPullRequestProject.resolve(linked, known: nil) {
            lookups += 1
            return try HubPullRequestProject.decodeLookup("{\"entry\":\(Self.entry(42, slug: "shop-hub"))}")
        }
        XCTAssertEqual(looked, "shop-hub")
        XCTAssertEqual(lookups, 1)

        let known = try await HubPullRequestProject.resolve(linked, known: "shop-hub") {
            lookups += 1
            return "other"
        }
        XCTAssertEqual(known, "shop-hub")

        let listed = try Self.page([42], next: nil).entries[0]
        let own = try await HubPullRequestProject.resolve(listed, known: nil) {
            lookups += 1
            return "other"
        }
        XCTAssertEqual(own, "shop")
        XCTAssertEqual(lookups, 1, "Rows that carry their project, or one already looked up, ask Hub nothing")
    }

    // MARK: Reviews

    func testReviewPayloadsCarryTheHeadCommit() throws {
        let head = String(repeating: "c", count: 40)
        let file = FfiFilePatch(newPath: "src/app.ts", oldPath: "src/old.ts", path: "src/app.ts", lines: [], binary: false)
        func comment(old: UInt32?, new: UInt32?, marker: String) -> [String: Any]? {
            let line = FfiPatchLine(oldLine: old, newLine: new, number: new ?? old, marker: marker, text: "x")
            guard let body = HubReviewBody.lineComment("Fix this", on: line, in: file, head: head),
                  let data = try? body.json().data(using: .utf8),
                  let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }
            return json
        }

        let added = try XCTUnwrap(comment(old: nil, new: 10, marker: "+"))
        XCTAssertEqual(added["verdict"] as? String, "comment")
        XCTAssertEqual(added["body"] as? String, "")
        XCTAssertEqual(added["commitId"] as? String, head)
        XCTAssertEqual(Set(added.keys), ["verdict", "body", "commitId", "comments"])
        let addedComment = try XCTUnwrap((added["comments"] as? [[String: Any]])?.first)
        XCTAssertEqual(addedComment["path"] as? String, "src/app.ts")
        XCTAssertEqual(addedComment["body"] as? String, "Fix this")
        XCTAssertEqual(addedComment["line"] as? Int, 10)
        XCTAssertEqual(addedComment["side"] as? String, "RIGHT")
        XCTAssertEqual(Set(addedComment.keys), ["path", "body", "line", "side"])

        let deleted = try XCTUnwrap((comment(old: 7, new: nil, marker: "-")?["comments"] as? [[String: Any]])?.first)
        XCTAssertEqual(deleted["line"] as? Int, 7)
        XCTAssertEqual(deleted["side"] as? String, "LEFT")

        let context = try XCTUnwrap(comment(old: 5, new: 6, marker: " "))
        XCTAssertEqual(context["commitId"] as? String, head)
        let contextComment = try XCTUnwrap((context["comments"] as? [[String: Any]])?.first)
        XCTAssertEqual(contextComment["line"] as? Int, 6)
        XCTAssertEqual(contextComment["side"] as? String, "RIGHT")

        XCTAssertNil(comment(old: nil, new: nil, marker: "@@"), "A hunk header has no line to comment on")
        let line = FfiPatchLine(oldLine: nil, newLine: 1, number: 1, marker: "+", text: "x")
        XCTAssertNil(HubReviewBody.lineComment("x", on: line, in: file, head: ""), "No head, no comment")

        let gone = FfiFilePatch(newPath: "/dev/null", oldPath: "src/gone.ts", path: "src/gone.ts", lines: [], binary: false)
        XCTAssertEqual(HubReviewBody.reviewPath(gone), "src/gone.ts")

        let verdict = HubReviewBody.verdict("approve", body: "Ship it", head: head)
        XCTAssertEqual(verdict, HubReviewBody(verdict: "approve", body: "Ship it", commitId: head, comments: []))
    }
}

/// Holds one read until the test lets it finish.
@MainActor
private final class Gate {
    private var continuation: CheckedContinuation<Void, Never>?
    var isWaiting: Bool { continuation != nil }

    func wait() async {
        await withCheckedContinuation { continuation = $0 }
    }

    func open() {
        continuation?.resume()
        continuation = nil
    }
}
