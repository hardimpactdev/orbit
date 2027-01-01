import XCTest
@testable import Conn

/// The Pull requests page reads and writes through Hub only. The fixtures are synthetic Hub replies
/// in the shapes of `contracts/github-pr/src/wire.rs` and `hub-projects`' pull request views.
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

    func testFailedRefreshRequestKeepsRowsAndShowsItsError() async throws {
        let model = WorkspacePullRequests()
        let shown = try Self.page([7, 8], next: nil)
        await model.load { _ in shown }

        // Hub times out on the sync request; the list read after it would have come back empty.
        let empty = try Self.page([], next: nil)
        var reads = 0
        await model.refresh(hub: { throw HubFailure(message: "Hub timed out.") }, page: { _ in
            reads += 1
            return empty
        })
        XCTAssertEqual(reads, 0, "A failed sync request reads no list")
        XCTAssertEqual(model.rows.map(\.number), [7, 8])
        XCTAssertEqual(model.failure, "Hub timed out.")
        XCTAssertFalse(model.loading)
        XCTAssertFalse(model.showsEmptyState(query: ""))

        await model.refresh(hub: {}, page: { _ in empty })
        XCTAssertNil(model.failure)
        XCTAssertTrue(model.showsEmptyState(query: ""))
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

    func testLateFirstVisitKeepsTheNewerVisitsListener() async throws {
        let model = WorkspacePullRequests(debounce: .zero)
        let follower = FakeFollower()
        let realtime = OrbitRealtime(hub: follower.hub)
        realtime.start()
        let gate = Gate()
        let shown = try Self.page([5], next: nil)
        var reads = 0
        var holdNext = true
        let page: @MainActor (String?) async throws -> HubPullRequestPage = { _ in
            reads += 1
            if holdNext {
                holdNext = false
                await gate.wait()
            }
            return shown
        }

        // Open the page; its first read stalls in Rust.
        let first = Task { @MainActor in await model.show(following: realtime, page: page) }
        while !gate.isWaiting { await Task.yield() }
        // Leave. Rust holds the read, also for a cancelled task, while Hub has news and connects again.
        first.cancel()
        follower.active?.onPullRequestsChanged()
        follower.connect()
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertTrue(gate.isWaiting)
        XCTAssertEqual(reads, 1, "A hidden page reads nothing")

        // Come back before that read returns.
        let second = Task { @MainActor in await model.show(following: realtime, page: page) }
        await Self.until { reads == 2 && !model.loading }
        follower.active?.onPullRequestsChanged()
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertTrue(gate.isWaiting)
        XCTAssertEqual(reads, 3, "Only the page on screen reads for a notice")

        // The first visit's read finally returns. The second visit still hears Hub.
        gate.open()
        await first.value
        follower.active?.onPullRequestsChanged()
        await Self.until { reads == 4 }
        XCTAssertEqual(model.rows.map(\.number), [5])

        second.cancel()
        await second.value
        follower.active?.onPullRequestsChanged()
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(reads, 4, "A hidden page reads nothing")
        XCTAssertEqual(follower.starts, 1, "A visit never restarts the app's follower")
        XCTAssertEqual(follower.stops, 0, "nor stops it")
    }

    /// A page that leaves while a notice's read runs asks for no further page of the list.
    func testLeavingEndsTheReadThatANoticeStarted() async throws {
        let model = WorkspacePullRequests(debounce: .zero)
        let follower = FakeFollower()
        let realtime = OrbitRealtime(hub: follower.hub)
        realtime.start()
        let gate = Gate()
        let whole = try Self.page([5], next: nil)
        let firstOfTwo = try Self.page([5], next: "p2")
        var reads = 0
        let visit = Task { @MainActor in
            await model.show(following: realtime) { _ in
                reads += 1
                guard reads == 2 else { return whole }
                await gate.wait()
                return firstOfTwo
            }
        }
        await Self.until { reads == 1 && !model.loading }
        follower.active?.onPullRequestsChanged()
        await Self.until { gate.isWaiting }
        visit.cancel()
        try await Task.sleep(for: .milliseconds(50))
        gate.open()
        await visit.value
        try await Task.sleep(for: .milliseconds(50))
        XCTAssertEqual(reads, 2)
    }

    private static func until(_ condition: @MainActor () -> Bool) async {
        for _ in 0..<100_000 {
            if condition() { return }
            await Task.yield()
        }
        XCTFail("Timed out waiting")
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

    // MARK: Review head

    private static let headA = String(repeating: "a", count: 40)
    private static let headB = String(repeating: "b", count: 40)

    func testVerdictAfterNewCommitsIsForTheReviewedDiff() {
        var revision = PullRequestReviewRevision()
        XCTAssertFalse(revision.detailLoaded(head: Self.headA))
        XCTAssertEqual(revision.verdictHead, Self.headA, "Before any diff, the verdict is for the detail on screen")
        XCTAssertNil(revision.commentHead)

        // Code at A.
        revision.diffLoaded(head: Self.headA)
        XCTAssertEqual(revision.commentHead, Self.headA)

        // The author pushes B; the reviewer goes back to Overview, which reads B.
        XCTAssertTrue(revision.detailLoaded(head: Self.headB), "The diff on screen is stale")
        XCTAssertNil(revision.commentHead, "No line comments until Code reads B")
        let verdict = HubReviewBody.verdict("approve", body: "", head: revision.verdictHead)
        XCTAssertEqual(verdict.commitId, Self.headA, "Approving B unseen is never sent")

        // Code reads B: comments and verdict move to B.
        revision.diffLoaded(head: Self.headB)
        XCTAssertEqual(revision.commentHead, Self.headB)
        XCTAssertEqual(revision.verdictHead, Self.headB)
        XCTAssertFalse(revision.detailLoaded(head: Self.headB))
        XCTAssertEqual(revision.commentHead, Self.headB)
    }

    func testDiffLoadIgnoresCachedDetailFromBeforeAPush() async throws {
        // Hub still caches detail at A, while the pull request (and its live diff) is at B.
        let hub = FakeHub(live: Self.headB, cached: Self.headA)
        let diff = try await hub.load()
        XCTAssertEqual(diff.head, Self.headB)
        XCTAssertEqual(diff.patches, ["diff at \(Self.headB) page 1", "diff at \(Self.headB) page 2"])
        XCTAssertEqual(diff.omitted, ["big.bin"])
        XCTAssertEqual(hub.evictions, 2)
    }

    func testDiffLoadReadsAgainWhenAPushLandsMidway() async throws {
        let hub = FakeHub(live: Self.headA, cached: nil)
        hub.pushes = [Self.headB]
        let diff = try await hub.load()
        XCTAssertEqual(diff.head, Self.headB)
        XCTAssertEqual(diff.patches, ["diff at \(Self.headB) page 1", "diff at \(Self.headB) page 2"])
    }

    func testDiffLoadGivesUpWhileThePullRequestKeepsChanging() async {
        let hub = FakeHub(live: Self.headA, cached: nil)
        hub.pushes = [Self.headB, Self.headA, Self.headB, Self.headA]
        do {
            _ = try await hub.load()
            XCTFail("A diff whose head moved must not load")
        } catch {
            XCTAssertEqual(error as? PullRequestDiffLoad.Failure, .headMoved)
        }
    }

    func testCancelledOverviewReadLeavesCodeConsistent() async throws {
        let model = PullRequestRecordModel()
        let hub = FakeRecordHub(head: Self.headA)
        await model.load(section: "Overview", hub: hub.hub)
        await model.load(section: "Code", hub: hub.hub)
        XCTAssertEqual(model.patches?.map(\.patch.path), [FakeRecordHub.file(Self.headA)])
        XCTAssertEqual(model.revision.commentHead, Self.headA)

        // The author pushes B. Overview starts reading B, then the reviewer goes back to Code.
        hub.head = Self.headB
        hub.holdDetail = true
        let overview = Task { @MainActor in await model.load(section: "Overview", hub: hub.hub) }
        while !hub.gate.isWaiting { await Task.yield() }
        overview.cancel()
        await model.load(section: "Code", hub: hub.hub)

        // B's detail arrives for the cancelled Overview: Code keeps A's diff, comments stay on A.
        hub.gate.open()
        await overview.value
        XCTAssertEqual(model.patches?.map(\.patch.path), [FakeRecordHub.file(Self.headA)])
        XCTAssertEqual(model.revision.commentHead, Self.headA)
        XCTAssertEqual(model.detail?.headSha, Self.headA)
        XCTAssertNil(model.failure)

        // Overview on screen reads B and drops A's diff; Code then reads B.
        await model.load(section: "Overview", hub: hub.hub)
        XCTAssertNil(model.patches)
        XCTAssertNil(model.revision.commentHead)
        XCTAssertEqual(model.revision.verdictHead, Self.headA)
        await model.load(section: "Code", hub: hub.hub)
        XCTAssertEqual(model.patches?.map(\.patch.path), [FakeRecordHub.file(Self.headB)])
        XCTAssertEqual(model.revision.commentHead, Self.headB)
        XCTAssertNil(model.failure)
    }

    func testRemovedFileKindFallsBackToEveryChangedFile() async throws {
        let model = PullRequestRecordModel()
        let hub = FakeRecordHub(head: Self.headA)
        // At A the pull request adds a file and edits another.
        hub.patch = FakeRecordHub.newFile("added.txt") + FakeRecordHub.edit("edited.txt")
        await model.load(section: "Overview", hub: hub.hub)
        await model.load(section: "Code", hub: hub.hub)
        let mixed = try XCTUnwrap(model.patches)
        XCTAssertEqual(Set(mixed.map(\.kind)), ["New", "Edited"])
        XCTAssertEqual(PullRequestRecord.FileChange.visible(mixed, selected: "New").map(\.patch.path), ["added.txt"])

        // The reviewer picks New; the author removes the new file and pushes B.
        let selected = "New"
        hub.head = Self.headB
        hub.patch = FakeRecordHub.edit("edited.txt")
        await model.load(section: "Overview", hub: hub.hub)
        await model.load(section: "Code", hub: hub.hub)
        let edits = try XCTUnwrap(model.patches)
        XCTAssertEqual(edits.map(\.kind), ["Edited"])
        XCTAssertEqual(PullRequestRecord.FileChange.filter(selected, in: edits), "Changed")
        XCTAssertEqual(PullRequestRecord.FileChange.visible(edits, selected: selected).map(\.patch.path), ["edited.txt"],
                       "The remaining edit stays reachable")
        XCTAssertEqual(model.revision.commentHead, Self.headB)
        XCTAssertEqual(PullRequestRecord.FileChange.filter("Edited", in: edits), "Edited")
        XCTAssertEqual(PullRequestRecord.FileChange.filter("Changed", in: []), "Changed")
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

/// Hub with a detail cache that only `evict` (Hub's refresh) clears, and a diff that is always
/// live. Each entry in `pushes` lands right after a diff page is read.
@MainActor
private final class FakeHub {
    var live: String
    var cached: String?
    var pushes: [String] = []
    private(set) var evictions = 0

    init(live: String, cached: String?) {
        self.live = live
        self.cached = cached
    }

    func load() async throws -> PullRequestDiffLoad {
        try await PullRequestDiffLoad.load(
            evict: {
                self.evictions += 1
                self.cached = nil
            },
            head: {
                if let cached = self.cached { return cached }
                self.cached = self.live
                return self.live
            },
            page: { cursor in
                let number = cursor == nil ? 1 : 2
                let page = PullRequestRecord.DiffPage(
                    patch: "diff at \(self.live) page \(number)", nextCursor: cursor == nil ? "2" : nil,
                    truncated: false, omittedFileStats: number == 2 ? [.init(path: "big.bin")] : nil)
                if number == 2, !self.pushes.isEmpty { self.live = self.pushes.removeFirst() }
                return page
            })
    }
}

/// One pull request on Hub whose diff changes one file named after the head commit.
@MainActor
private final class FakeRecordHub {
    var head: String
    var holdDetail = false
    /// The diff to serve; `nil` edits one file named after the head.
    var patch: String?
    let gate = Gate()

    init(head: String) { self.head = head }

    static func file(_ head: String) -> String { "file-\(head.prefix(1)).txt" }

    static func edit(_ name: String) -> String {
        "diff --git a/\(name) b/\(name)\n--- a/\(name)\n+++ b/\(name)\n@@ -1 +1 @@\n-old\n+new\n"
    }

    static func newFile(_ name: String) -> String {
        "diff --git a/\(name) b/\(name)\nnew file mode 100644\n--- /dev/null\n+++ b/\(name)\n@@ -0,0 +1 @@\n+new\n"
    }

    var hub: PullRequestRecordModel.Hub {
        .init(
            detail: {
                if self.holdDetail {
                    self.holdDetail = false
                    await self.gate.wait()
                }
                return try HubPullRequestView<PullRequestRecord.Detail>.decode("""
                {"data":{"title":"Change","body":"","additions":1,"deletions":1,"changedFiles":1,
                 "headSha":"\(self.head)","checks":[],
                 "capabilities":{"diff":true,"review":{"inlineComment":true,"verdicts":["comment"]}},
                 "viewerPermissions":{"comment":true,"verdicts":["comment"]}}}
                """)
            },
            evict: {},
            diff: { _ in
                return PullRequestRecord.DiffPage(
                    patch: self.patch ?? Self.edit(Self.file(self.head)),
                    nextCursor: nil, truncated: false, omittedFileStats: nil)
            },
            activity: { throw CancellationError() })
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
