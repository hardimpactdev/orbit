import os
import SwiftUI
import UIKit
import XCTest
@testable import Conn

@MainActor
final class ThreadFeedScrollTests: XCTestCase {
    func testThinkingShimmerStartsOnFirstNonzeroLayoutAndStopsOnRemoval() throws {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.first as? UIWindowScene)
        let window = UIWindow(windowScene: scene)
        let view = ShimmerHighlightView()
        window.addSubview(view)
        let mask = view.label.layer.mask
        XCTAssertNil(mask?.animation(forKey: "conn.shimmer"))

        view.frame = CGRect(x: 0, y: 0, width: 100, height: 24)
        view.layoutIfNeeded()
        XCTAssertNotNil(mask?.animation(forKey: "conn.shimmer"))

        view.removeFromSuperview()
        XCTAssertNil(mask?.animation(forKey: "conn.shimmer"))
    }

    /// `scene`: SwiftUI draws only in a window that is on screen.
    private func makeController(width: CGFloat = 390, height: CGFloat = 844,
                                scene: UIWindowScene? = nil) -> (UIWindow, ThreadFeedController) {
        let chrome = FeedChrome()
        let controller = ThreadFeedController(chrome: chrome)
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: width, height: height))
        window.windowScene = scene
        window.rootViewController = controller
        window.makeKeyAndVisible()
        controller.view.layoutIfNeeded()
        controller.reset(thread: "test-thread")
        controller.hasContent = true
        return (window, controller)
    }

    private func makeRows(_ range: ClosedRange<Int>, height: CGFloat = 140) -> [FeedRow] {
        range.map { i in
            FeedRow(id: "e:item-\(i)", gap: 24, signature: i, itemIds: ["item-\(i)"]) {
                AnyView(
                    Color.clear
                        .frame(maxWidth: .infinity)
                        .frame(height: height)
                )
            }
        }
    }

    /// Pulling upward on a short tail (fits inside one screen) while `hasEarlier == true` or
    /// `loadingEarlier == true` must NEVER re-pin on settle and snap back to the bottom when
    /// the older page arrives.
    func testShortTailPullDoesNotSnapBackToBottomWhenOlderPageArrives() {
        let (window, controller) = makeController()
        defer { _ = window }

        var pageRequests: [Bool] = []
        controller.onPage = { newer in
            pageRequests.append(newer)
            return true
        }
        controller.updatePaginationState(hasEarlier: true, loadingEarlier: false, hasNewer: false, loadingNewer: false)
        controller.update(rows: makeRows(20...21, height: 120), bottomPadding: 38)
        controller.view.layoutIfNeeded()

        XCTAssertTrue(controller.isPinnedForTest, "starts pinned at bottom")

        // User drags upward from a short tail (atTop == true, distance <= 24).
        let cv = controller.scrollViewForTest
        controller.scrollViewWillBeginDragging(cv)
        controller.setScrollingUpForTest(true)
        controller.triggerPrefetchForTest(newer: false)
        XCTAssertEqual(pageRequests, [false], "requested earlier page")

        // Core reports loadingEarlier = true; user lifts finger and UIKit settles at distance == 0.
        controller.updatePaginationState(hasEarlier: true, loadingEarlier: true, hasNewer: false, loadingNewer: false)
        controller.triggerSettleForTest()
        XCTAssertFalse(controller.isPinnedForTest, "must stay unpinned while loadingEarlier is in flight")

        // Even if loadingEarlier hasn't flipped yet on a short tail at the top edge, settle must not re-pin.
        controller.updatePaginationState(hasEarlier: true, loadingEarlier: false, hasNewer: false, loadingNewer: false)
        controller.setScrollingUpForTest(true)
        controller.triggerSettleForTest()
        XCTAssertFalse(controller.isPinnedForTest, "must stay unpinned after upward pull at top of short tail")

        // Older page prepends 15 rows above item-20.
        let anchorBefore = controller.rowFrameForTest("e:item-20")!.minY - (cv.contentOffset.y + cv.adjustedContentInset.top)
        controller.updatePaginationState(hasEarlier: false, loadingEarlier: false, hasNewer: false, loadingNewer: false)
        controller.update(rows: makeRows(5...19, height: 220) + makeRows(20...21, height: 120), bottomPadding: 38)

        XCTAssertFalse(controller.isPinnedForTest, "must stay unpinned after older page arrives")
        let anchorAfter = controller.rowFrameForTest("e:item-20")!.minY - (cv.contentOffset.y + cv.adjustedContentInset.top)
        XCTAssertEqual(anchorAfter, anchorBefore, accuracy: 1.0, "anchored row stays at exact screen Y instead of jumping")
        XCTAssertGreaterThan(cv.contentOffset.y + cv.adjustedContentInset.top, 200, "prepended older rows are now scrollable above the viewport")

        // New messages arriving at the end while unpinned must not snap the reader back to the bottom.
        controller.update(rows: makeRows(5...19, height: 220) + makeRows(20...21, height: 120) + makeRows(22...23, height: 260), bottomPadding: 38)
        XCTAssertFalse(controller.isPinnedForTest, "stays unpinned when newer content arrives at the end")
        let anchorAfterAppend = controller.rowFrameForTest("e:item-20")!.minY - (cv.contentOffset.y + cv.adjustedContentInset.top)
        XCTAssertEqual(anchorAfterAppend, anchorBefore, accuracy: 1.0, "anchored row stays put when a newer message appends")
        XCTAssertGreaterThan(cv.maxOffsetY - cv.contentOffset.y, 200, "did not snap back to the end")
    }

    /// A dropped or declined `onPage` callback (e.g. before `hasEarlier` syncs or while busy)
    /// must never lock `requestedOlderEdge` and block subsequent upward pagination.
    func testDeclinedOrEarlyPrefetchNeverLocksOlderEdge() {
        let (window, controller) = makeController()
        defer { _ = window }

        var accept = false
        var calls = 0
        controller.onPage = { newer in
            guard !newer else { return false }
            calls += 1
            return accept
        }

        // Initially cached snapshot does not know about earlier pages yet.
        controller.updatePaginationState(hasEarlier: false, loadingEarlier: false, hasNewer: false, loadingNewer: false)
        controller.update(rows: makeRows(10...19, height: 150), bottomPadding: 38)
        let cv = controller.scrollViewForTest
        controller.scrollViewWillBeginDragging(cv)
        cv.contentOffset.y = -cv.adjustedContentInset.top + 40
        controller.setScrollingUpForTest(true)
        controller.triggerPrefetchForTest(newer: false)
        XCTAssertEqual(calls, 0, "must not fire while hasEarlier is false")

        // Snapshot updates with hasEarlier = true, but store declines once (e.g. pendingSeek).
        controller.updatePaginationState(hasEarlier: true, loadingEarlier: false, hasNewer: false, loadingNewer: false)
        controller.triggerPrefetchForTest(newer: false)
        XCTAssertEqual(calls, 1, "tried once when hasEarlier became true")

        // Store now accepts; without a new drag, prefetch must retry and succeed.
        accept = true
        controller.triggerPrefetchForTest(newer: false)
        XCTAssertEqual(calls, 2, "declined callback must not poison requestedOlderEdge")

        // Duplicate call at the same edge while accepted must coalesce.
        controller.triggerPrefetchForTest(newer: false)
        XCTAssertEqual(calls, 2, "accepted request coalesces at same edge")
    }

    /// Prepending tall older rows while unpinned must immediately measure the boundary rows above
    /// the reader's anchor before layout so scrolling upward across the page seam never hits
    /// unmeasured 120 pt estimate jumps.
    func testPrependMeasuresBoundaryRowsAboveAnchorWithoutDrift() {
        let (window, controller) = makeController()
        defer { _ = window }

        controller.updatePaginationState(hasEarlier: true, loadingEarlier: false, hasNewer: false, loadingNewer: false)
        controller.update(rows: makeRows(30...45, height: 180), bottomPadding: 38)

        let cv = controller.scrollViewForTest
        controller.scrollViewWillBeginDragging(cv)
        // Scroll near the top of the current page (around item 31).
        let row31Top = controller.rowFrameForTest("e:item-31")!.minY
        cv.contentOffset.y = row31Top - cv.adjustedContentInset.top - 20
        controller.setScrollingUpForTest(true)

        let beforeY = controller.rowFrameForTest("e:item-31")!.minY - (cv.contentOffset.y + cv.adjustedContentInset.top)

        // Prepend 30 tall rows (360 pt each — 3x larger than the 120 pt estimate).
        controller.updatePaginationState(hasEarlier: true, loadingEarlier: false, hasNewer: false, loadingNewer: false)
        controller.update(rows: makeRows(0...45, height: 360), bottomPadding: 38)

        let afterY = controller.rowFrameForTest("e:item-31")!.minY - (cv.contentOffset.y + cv.adjustedContentInset.top)
        XCTAssertEqual(afterY, beforeY, accuracy: 1.0, "anchor row stays put across tall prepend")

        let measured = controller.measuredIdsForTest
        XCTAssertTrue(measured.contains("e:item-29"), "row immediately above seam is pre-measured")
        XCTAssertTrue(measured.contains("e:item-28"), "second row above seam is pre-measured")
        XCTAssertTrue(measured.contains("e:item-27"), "third row above seam is pre-measured")
        XCTAssertEqual(controller.rowFrameForTest("e:item-29")!.height, 360, accuracy: 1.0, "seam row uses measured height, not 120 pt estimate")
    }

    // MARK: - A streaming reply out of view

    /// A reply drawn as the feed draws it, counting each time it is sized and drawn in any host.
    private func replyRow(_ text: String, cacheID: String, work: RowWork = RowWork()) -> FeedRow {
        FeedRow(id: "e:reply", gap: 24, signature: text.hashValue, itemIds: ["reply"]) {
            AnyView(
                CountedLayout(work: work) {
                    MarkdownView(source: text, messageStyle: .assistant, cacheID: cacheID)
                        .background { DrawnText(text: text) }
                        // SwiftUI may draw off the main thread.
                        .background { Canvas { @Sendable _, _ in work.drew() } }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, 12)
            )
        }
    }

    /// The Thinking row under a running reply.
    private var liveRow: FeedRow {
        FeedRow(id: "live", gap: 24, signature: 1) { AnyView(Color.clear.frame(height: 24)) }
    }

    /// Lets SwiftUI and Core Animation commit frames, as between two flushes: for `seconds`, and until the display has
    /// passed three frames. The feed moves and draws with a frame, and on a busy machine the time alone passes without one.
    private func runFrames(_ seconds: TimeInterval = 0.04, line: UInt = #line) {
        let frames = FrameCounter()
        defer { frames.stop() }
        let end = Date(timeIntervalSinceNow: seconds)
        let limit = Date(timeIntervalSinceNow: seconds + 30)
        while Date() < end || frames.count < 3 {
            guard Date() < limit else { return XCTFail("the display drew no frames", line: line) }
            RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.005))
        }
    }

    private func screenY(_ id: String, in controller: ThreadFeedController) throws -> CGFloat {
        try XCTUnwrap(controller.rowFrameForTest(id)).minY - controller.scrollViewForTest.contentOffset.y
    }

    private func replyLine(_ index: Int, code: Bool) -> String {
        let text = "Line \(index): zażółć gęślą jaźń, 日本語のテキスト, e\u{301}, 👩‍👩‍👧‍👦 and 🇳🇱 wrap over more than one line."
        return (index == 0 ? "" : "\n\n") + text + (code ? " Run `let café = \"☕️ \(index)\"` next." : "")
    }

    /// The reply's cell draws `text` in full: that exact text, at the height it takes on its own.
    private func assertReplyShown(_ text: String, row: FeedRow, in controller: ThreadFeedController,
                                  _ message: String, line: UInt = #line) throws {
        let cv = controller.scrollViewForTest
        let probe = try XCTUnwrap(cv.visibleCells.flatMap { $0.descendants(DrawnTextView.self) }.first,
                                  "\(message): the reply has a cell", line: line)
        XCTAssertEqual(Array(probe.text.unicodeScalars), Array(text.unicodeScalars), "\(message): exact text", line: line)

        let reference = UIHostingController(rootView: AnyView(row.content().fixedSize(horizontal: false, vertical: true)))
        reference.safeAreaRegions = []
        let expected = reference.sizeThatFits(in: CGSize(width: cv.bounds.width, height: .greatestFiniteMagnitude)).height
        let frame = try XCTUnwrap(controller.rowFrameForTest("e:reply"), line: line)
        XCTAssertEqual(frame.height, expected, accuracy: 1, "\(message): full height", line: line)
        // The text's own bounds, as laid out in the cell: neither cut short nor overrunning it.
        XCTAssertEqual(probe.bounds.height, expected, accuracy: 1, "\(message): not clipped", line: line)
    }

    /// While the reader is in earlier messages, a reply growing just below the view is neither
    /// sized nor drawn per flush, and no hidden host keeps it on screen.
    func testOffscreenStreamingSkipsRepeatedMeasurement() throws {
        let flushes = 20
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.first as? UIWindowScene)
        for code in [false, true] {
            let name = code ? "inline code" : "plain text"
            let (window, controller) = makeController(scene: scene)
            defer { window.isHidden = true }
            let work = RowWork()
            let cacheID = "offscreen-" + UUID().uuidString
            let history = makeRows(1...8, height: 300)
            var text = replyLine(0, code: code)
            func flush(_ index: Int) {
                text += replyLine(index, code: code)
                controller.update(rows: history + [replyRow(text, cacheID: cacheID, work: work), liveRow], bottomPadding: 38)
                runFrames()
            }
            controller.update(rows: history + [replyRow(text, cacheID: cacheID, work: work), liveRow], bottomPadding: 38)
            runFrames()

            // The reply starts 20 pt below the view.
            let cv = controller.scrollViewForTest
            controller.scrollViewWillBeginDragging(cv)
            cv.contentOffset.y = try XCTUnwrap(controller.rowFrameForTest("e:reply")).minY - cv.bounds.height - 20
            controller.triggerSettleForTest()
            runFrames(0.2)
            XCTAssertFalse(controller.isPinnedForTest)

            work.reset()
            for index in 1...flushes { flush(index) }
            print("FEEDPROOF offscreen \(name): sizes=\(work.sizes) draws=\(work.draws) flushes=\(flushes)")
            XCTAssertEqual(work.sizes, 0, "\(name): sized out of view")
            XCTAssertEqual(work.draws, 0, "\(name): drawn out of view")
            XCTAssertFalse(controller.view.descendants(DrawnTextView.self).contains { $0.text == text },
                           "\(name): a hidden host keeps the reply")

            // Scrolling toward it a little after each flush, with the reply still out of view.
            func screenEdgeDistance() throws -> CGFloat { try screenY("e:reply", in: controller) - cv.bounds.height }
            cv.contentOffset.y += try screenEdgeDistance() - 200
            runFrames()
            work.reset()
            for index in flushes + 1...flushes * 2 {
                flush(index)
                let before = try screenY("e:item-8", in: controller)
                cv.contentOffset.y += 5
                runFrames()
                XCTAssertEqual(try screenY("e:item-8", in: controller), before - 5, accuracy: 0.5, "\(name): approach does not jump")
            }
            XCTAssertEqual(try screenEdgeDistance(), 100, accuracy: 0.5, "\(name): still out of view")
            print("FEEDPROOF approaching \(name): sizes=\(work.sizes) draws=\(work.draws) flushes=\(flushes)")
            XCTAssertEqual(work.sizes, 0, "\(name): sized while approached")
            XCTAssertEqual(work.draws, 0, "\(name): drawn while approached")

            // Across the edge it is current and whole at once, and nothing in view jumps.
            while try screenEdgeDistance() > -20 {
                let before = try screenY("e:item-8", in: controller)
                cv.contentOffset.y += 5
                runFrames()
                XCTAssertEqual(try screenY("e:item-8", in: controller), before - 5, accuracy: 0.5, "\(name): entry does not jump")
            }
            XCTAssertGreaterThan(work.sizes, 0, "\(name): sized on entry")
            try assertReplyShown(text, row: replyRow(text, cacheID: cacheID), in: controller, "\(name) on entry")

            // Control: the same reply in view is sized and drawn for each flush.
            controller.perform(FeedScrollRequest(target: .end))
            runFrames(0.2)
            XCTAssertTrue(controller.isPinnedForTest)
            work.reset()
            for index in flushes * 2 + 1...flushes * 3 { flush(index) }
            print("FEEDPROOF visible \(name): sizes=\(work.sizes) draws=\(work.draws) flushes=\(flushes)")
            XCTAssertGreaterThanOrEqual(work.sizes, flushes, "\(name): sized in view")
            XCTAssertGreaterThanOrEqual(work.draws, flushes, "\(name): drawn in view")
            let holders = controller.view.descendants(DrawnTextView.self).filter { $0.text == text }
            XCTAssertEqual(holders.count, 1, "\(name): only its cell keeps the reply")
        }
    }

    /// Growth out of view never moves what is read, and the reply is current and complete when the
    /// reader comes back to it: mid-stream, after it completed out of view, and pinned at the end.
    func testStreamingReplyReentryPreservesAnchorAndHeight() throws {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.first as? UIWindowScene)
        // Text comes with the whole feed, or to its row alone.
        for (code, alone) in [(false, false), (true, false), (false, true), (true, true)] {
            let name = (code ? "inline code" : "plain text") + (alone ? ", its row alone" : "")
            let (window, controller) = makeController(scene: scene)
            defer { window.isHidden = true }
            let cv = controller.scrollViewForTest
            let cacheID = "reentry-" + UUID().uuidString
            let history = makeRows(1...8, height: 300)
            var text = replyLine(0, code: code)
            var lines = 1
            var running = true
            var wasRunning = true
            func render() {
                controller.update(rows: history + [replyRow(text, cacheID: cacheID)] + (running ? [liveRow] : []),
                                  bottomPadding: 38)
                runFrames()
            }
            func grow() {
                text += replyLine(lines, code: code)
                lines += 1
                guard alone, running == wasRunning else {
                    wasRunning = running
                    return render()
                }
                XCTAssertTrue(controller.update(row: replyRow(text, cacheID: cacheID)), "\(name): the row takes its text")
                runFrames()
            }
            func scrollAway() throws {
                controller.scrollViewWillBeginDragging(cv)
                cv.contentOffset.y = try XCTUnwrap(controller.rowFrameForTest("e:reply")).minY - cv.bounds.height - 20
                controller.triggerSettleForTest()
                runFrames()
                XCTAssertFalse(controller.isPinnedForTest)
            }
            /// Scrolls down until the reply fills the view: each step moves the messages by just that step.
            func comeBack(_ message: String) throws {
                for step in 1...12 {
                    let before = try screenY("e:item-8", in: controller)
                    cv.contentOffset.y += 60
                    runFrames()
                    XCTAssertEqual(try screenY("e:item-8", in: controller), before - 60, accuracy: 0.5,
                                   "\(message): step \(step) does not jump")
                }
                try assertReplyShown(text, row: replyRow(text, cacheID: cacheID), in: controller, message)
            }
            render()

            try scrollAway()
            let anchor = try screenY("e:item-7", in: controller)
            for _ in 0..<12 {
                grow()
                XCTAssertEqual(try screenY("e:item-7", in: controller), anchor, accuracy: 0.5, "\(name): anchor while streaming")
            }
            try comeBack("\(name) mid-stream")
            // In view and unpinned, it goes on growing downward.
            let inView = try screenY("e:reply", in: controller)
            grow()
            XCTAssertEqual(try screenY("e:reply", in: controller), inView, accuracy: 0.5, "\(name): in view while streaming")
            try assertReplyShown(text, row: replyRow(text, cacheID: cacheID), in: controller, "\(name) in view")

            try scrollAway()
            let secondAnchor = try screenY("e:item-7", in: controller)
            for _ in 0..<6 { grow() }
            running = false
            grow()
            XCTAssertEqual(try screenY("e:item-7", in: controller), secondAnchor, accuracy: 0.5, "\(name): anchor after completion")
            try comeBack("\(name) completed")

            // Back at the end, the next reply text keeps the end in view.
            controller.perform(FeedScrollRequest(target: .end))
            runFrames()
            running = true
            for _ in 0..<4 {
                grow()
                XCTAssertTrue(controller.isPinnedForTest)
                XCTAssertEqual(cv.contentOffset.y, cv.maxOffsetY, accuracy: 0.5, "\(name): follows the end")
            }
            try assertReplyShown(text, row: replyRow(text, cacheID: cacheID), in: controller, "\(name) pinned")
        }
    }
}

// MARK: - Text appended to a streaming reply, from the store to its row

extension ThreadFeedScrollTests {
    /// The real screen on a store whose core this test plays.
    private struct Screen {
        let window: UIWindow
        let session: StreamSession
        let store: CoreStore
        let feed: ThreadFeedController
    }

    private func openScreen(_ first: FfiThreadSnapshot) throws -> Screen {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.first as? UIWindowScene)
        let session = StreamSession(noHandle: .init())
        let store = CoreStore(scope: "test-" + UUID().uuidString, session: session)
        store.openThread(first.threadId)
        store.handleThread(first, connectionId: session.connection)
        let window = UIWindow(windowScene: scene)
        window.rootViewController = UIHostingController(rootView: NavigationStack { Self.screen(store, first.threadId) })
        window.makeKeyAndVisible()
        runFrames(0.3)
        let feed = try XCTUnwrap(window.rootViewController?.firstDescendant(ThreadFeedController.self))
        return Screen(window: window, session: session, store: store, feed: feed)
    }

    private static func screen(_ store: CoreStore, _ thread: String) -> ThreadView {
        ThreadView(store: store, threadId: thread, initialTitle: "Test", initialProjectTitle: nil, initialBranch: nil,
                   initialSettled: false, onOpenThread: { _, _ in }, onOpenLink: { _ in }, onTemplate: { _ in },
                   onOpenPullRequest: { _ in })
    }

    /// `count` finished messages, each several lines tall.
    private func history(_ count: Int) -> [FfiTimelineEntry] {
        (0..<count).map { index in
            let text = (0..<9).map { "Message \(index), line \($0)." }.joined(separator: "\n\n")
            return index.isMultiple(of: 2)
                ? .user(id: "h\(index)", text: text, createdAt: nil, createdByAgent: false, isSteer: false, runId: nil, attachments: [])
                : reply(text, id: "h\(index)", streaming: false)
        }
    }

    private func reply(_ text: String, id: String = "reply", streaming: Bool = true) -> FfiTimelineEntry {
        .assistant(id: id, markdown: text, streaming: streaming, createdAt: nil, runId: "run",
                   status: streaming ? .running : .completed)
    }

    private func thread(_ entries: [FfiTimelineEntry], revision: UInt64, id: String,
                        title: String = "Test", working: Bool = true) -> FfiThreadSnapshot {
        FfiThreadSnapshot(
            hasEarlier: false, loadingEarlier: false, hasNewer: false, loadingNewer: false,
            historyRequestId: nil, historyFailed: false, threadId: id, projectId: "p", title: title, branch: nil,
            modelLabel: nil, modelInstanceId: nil, activeExecutedModel: nil, entries: entries, outbox: [],
            feedDetails: [:], delegatedTaskIds: [:], workGroups: [], working: working,
            activeRunId: working ? "run" : nil, queuedCount: 0, synchronized: true, pendingApprovals: [],
            pendingQuestion: nil, activeWorkStartedAtMs: nil, serverClockOffsetMs: 0, turnAgents: nil, queueRows: [],
            openState: .init(goal: nil, activity: working ? .working : .idle, pendingRequest: nil, unread: false,
                             staleRequestEntryIds: []),
            revision: revision
        )
    }

    private func append(_ text: String, to shown: String, base: UInt64, revision: UInt64, thread: String) -> FfiThreadAppend {
        FfiThreadAppend(threadId: thread, baseRevision: base, revision: revision, entryId: "reply",
                        baseLength: UInt64(shown.utf8.count), text: text, createdAt: nil)
    }

    private func scalars(_ entries: [FfiTimelineEntry]?) -> [[Unicode.Scalar]] {
        (entries ?? []).map { entry in
            switch entry {
            case let .user(id, text, _, _, _, _, _), let .assistant(id, text, _, _, _, _): Array((id + "|" + text).unicodeScalars)
            default: Array(entry.entryId.unicodeScalars)
            }
        }
    }

    private func mainThreadTime() -> UInt64 { clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) }

    /// The same reply growing under 8 and under 462 entries reads, sizes and lays out the same
    /// rows: its own and those under it when it is in view, and none while it is far below.
    func testStreamingAppendSkipsUnchangedHistory() throws {
        struct Work: Equatable {
            var rowsRead = 0, framesBuilt = 0, hiddenSizes = 0, cellsDrawn = 0
        }
        let appends = 25
        for code in [false, true] {
            for pinned in [true, false] {
                var results: [Int: Work] = [:]
                for count in [8, 462] {
                    let name = "\(count) entries, \(pinned ? "pinned" : "far above"), \(code ? "inline code" : "plain text")"
                    let earlier = history(count - 1)
                    // The store keeps the reading place of each thread.
                    let id = "thread-" + UUID().uuidString
                    let screen = try openScreen(thread(earlier, revision: 1, id: id))
                    defer { screen.window.isHidden = true }
                    let (store, feed) = (screen.store, screen.feed)
                    let cv = feed.scrollViewForTest

                    // The first text shows with its snapshot's own pass.
                    var text = replyLine(0, code: code)
                    store.handleThread(thread(earlier + [reply(text)], revision: 2, id: id), connectionId: 1)
                    let sent = Date()
                    while !feed.isCurrentInViewForTest("e:reply"), Date().timeIntervalSince(sent) < 1 { runFrames(0.005) }
                    print("APPENDPROOF \(name): first text shown after \(Int(Date().timeIntervalSince(sent) * 1000))ms")
                    XCTAssertTrue(feed.isPinnedForTest, name)
                    XCTAssertTrue(feed.isCurrentInViewForTest("e:reply"), "\(name): first text")

                    if !pinned {
                        feed.scrollViewWillBeginDragging(cv)
                        feed.setScrollingUpForTest(true)
                        cv.contentOffset.y = -cv.adjustedContentInset.top
                        feed.triggerSettleForTest()
                        XCTAssertFalse(feed.isPinnedForTest, name)
                    }
                    // Hidden sizing of the history itself comes to an end.
                    let limit = Date(timeIntervalSinceNow: 20)
                    while feed.measuredIdsForTest.count < feed.orderForTest.count, Date() < limit { runFrames(0.05) }
                    runFrames(0.1)
                    let anchor = pinned ? 0 : try screenY("e:h0", in: feed)
                    if !pinned {
                        XCTAssertGreaterThan(try screenY("e:reply", in: feed), cv.bounds.height * 1.5, "\(name): far below")
                    }

                    func work() -> Work {
                        Work(rowsRead: feed.rowsReadForTest, framesBuilt: feed.framesBuiltForTest,
                             hiddenSizes: feed.hiddenSizesForTest, cellsDrawn: feed.cellsDrawnForTest)
                    }
                    let before = work()
                    let buffer = store.openThread?.entries.withUnsafeBufferPointer { UInt(bitPattern: $0.baseAddress) }
                    var busy: UInt64 = 0
                    for index in 1...appends {
                        let more = replyLine(index, code: code)
                        let start = mainThreadTime()
                        store.handleThreadAppend(append(more, to: text, base: UInt64(index + 1), revision: UInt64(index + 2), thread: id), connectionId: 1)
                        cv.layoutIfNeeded()
                        busy += mainThreadTime() - start
                        text += more
                        // Current in the cell at once: nothing waits for another pass.
                        if pinned { XCTAssertTrue(feed.isCurrentInViewForTest("e:reply"), "\(name): append \(index)") }
                        runFrames(0.02)
                        if pinned {
                            XCTAssertEqual(cv.contentOffset.y, cv.maxOffsetY, accuracy: 0.5, "\(name): follows the end")
                        } else {
                            XCTAssertEqual(try screenY("e:h0", in: feed), anchor, accuracy: 0.5, "\(name): anchor")
                        }
                    }
                    let after = work()
                    let used = Work(rowsRead: after.rowsRead - before.rowsRead, framesBuilt: after.framesBuilt - before.framesBuilt,
                                    hiddenSizes: after.hiddenSizes - before.hiddenSizes, cellsDrawn: after.cellsDrawn - before.cellsDrawn)
                    results[count] = used
                    print("APPENDPROOF \(name): appends=\(appends) \(used) store+feed=\(busy / UInt64(appends) / 1000)us/append")
                    XCTAssertEqual(used.rowsRead, 0, "\(name): no row is rebuilt, hashed or compared")
                    XCTAssertEqual(used.hiddenSizes, 0, "\(name): nothing is measured out of view")
                    XCTAssertEqual(used.cellsDrawn, pinned ? appends : 0, "\(name): only the reply is drawn")
                    if !pinned { XCTAssertEqual(used.framesBuilt, 0, "\(name): no layout") }
                    XCTAssertEqual(store.openThread?.entries.withUnsafeBufferPointer { UInt(bitPattern: $0.baseAddress) }, buffer,
                                   "\(name): the window is not copied")
                    XCTAssertEqual(scalars(store.openThread?.entries), scalars(earlier + [reply(text)]), "\(name): exact text")

                    // Back at the end: current, whole, and the height a fresh host gives it.
                    let signature = feed.signatureForTest("e:reply")
                    if !pinned {
                        feed.perform(FeedScrollRequest(target: .end))
                        runFrames(0.1)
                        // The jump button went: SwiftUI hands over the rows of its last pass again.
                        XCTAssertEqual(feed.signatureForTest("e:reply"), signature, "\(name): no older text comes back")
                    }
                    XCTAssertTrue(feed.isCurrentInViewForTest("e:reply"), "\(name): in view")
                    XCTAssertEqual(try XCTUnwrap(feed.rowFrameForTest("e:reply")).height,
                                   try XCTUnwrap(feed.freshHeightForTest("e:reply")), accuracy: 0.5, "\(name): height")
                    // The next full pass agrees with every append: the reply is not drawn again.
                    let settled = work()
                    store.handleThread(thread(earlier + [reply(text)], revision: 100, id: id, title: "Renamed"), connectionId: 1)
                    runFrames(0.05)
                    XCTAssertEqual(feed.rowsReadForTest - settled.rowsRead, count + 1, "\(name): a snapshot reads every row")
                    XCTAssertEqual(feed.signatureForTest("e:reply"), signature, name)
                    XCTAssertEqual(feed.cellsDrawnForTest, settled.cellsDrawn, "\(name): and redraws none")
                }
                XCTAssertEqual(results[8], results[462], "the same work under 8 and 462 entries")
            }
        }
    }

    /// What is on screen is the authoritative thread after everything but a clean append, and an
    /// append made for another state never applies.
    func testStreamingAppendReconcilesAuthoritativeState() throws {
        // The store keeps the reading place of each thread.
        let (first, second) = ("first-" + UUID().uuidString, "second-" + UUID().uuidString)
        let earlier = history(3)
        var text = "Zaz\u{307}o\u{301}łć 👩‍👩‍👧"
        let screen = try openScreen(thread(earlier + [reply(text)], revision: 10, id: first))
        defer { screen.window.isHidden = true }
        let (store, session, feed) = (screen.store, screen.session, screen.feed)
        func check(_ entries: [FfiTimelineEntry], _ message: String, line: UInt = #line) {
            runFrames(0.05)
            XCTAssertEqual(scalars(store.openThread?.entries), scalars(entries), message, line: line)
            XCTAssertEqual(store.openThread?.entries, entries, message, line: line)
            XCTAssertEqual(feed.orderForTest.filter { $0.hasPrefix("e:") }, entries.map { "e:" + $0.entryId }, message, line: line)
            XCTAssertTrue(feed.isCurrentInViewForTest("e:" + entries.last!.entryId), "\(message): on screen", line: line)
            XCTAssertEqual(feed.rowFrameForTest("e:" + entries.last!.entryId)!.height,
                           feed.freshHeightForTest("e:" + entries.last!.entryId)!, accuracy: 0.5, "\(message): height", line: line)
        }
        func add(_ more: String, base: UInt64, revision: UInt64, connection: UInt64 = 1) {
            store.handleThreadAppend(append(more, to: text, base: base, revision: revision, thread: first), connectionId: connection)
        }

        // An append may start inside a grapheme: a joiner and the rest of a family, a lone accent.
        for (index, more) in ["\u{200d}👦", " e", "\u{301} `ko\u{308}d`"].enumerated() {
            add(more, base: UInt64(10 + index), revision: UInt64(11 + index))
            text += more
        }
        check(earlier + [reply(text)], "appended")

        // Delivered twice, late, or made for another length: nothing applies.
        add("twice", base: 12, revision: 13)
        XCTAssertEqual(session.client.resyncs, 0, "a late append is dropped")
        store.handleThreadAppend(append("short", to: "x", base: 13, revision: 14, thread: first), connectionId: 1)
        add("gap", base: 15, revision: 16)
        XCTAssertEqual(session.client.resyncs, 1, "one request for the thread, however many do not fit")
        check(earlier + [reply(text)], "refused")
        text += " and what was missed"
        store.handleThread(thread(earlier + [reply(text)], revision: 17, id: first), connectionId: 1)
        check(earlier + [reply(text)], "resynced")
        store.handleThread(thread(earlier, revision: 16, id: first), connectionId: 1)
        check(earlier + [reply(text)], "an overtaken snapshot")

        // A rewrite, and a message that arrived with it.
        text = "Rewritten"
        let asked = FfiTimelineEntry.user(id: "asked", text: "And?", createdAt: nil, createdByAgent: false,
                                          isSteer: false, runId: nil, attachments: [])
        store.handleThread(thread(earlier + [asked, reply(text)], revision: 18, id: first), connectionId: 1)
        check(earlier + [asked, reply(text)], "replaced")
        add(" on", base: 18, revision: 19)
        text += " on"
        check(earlier + [asked, reply(text)], "appended after a replacement")

        // Reconnected: the old connection has no say, and the new one starts from its snapshot.
        session.reconnect(as: 2)
        store.handleState(session.state())
        add(" stale", base: 19, revision: 20)
        check(earlier + [asked, reply(text)], "the old connection's append")
        text = "Rewritten on the server"
        store.handleThread(thread(earlier + [asked, reply(text)], revision: 21, id: first), connectionId: 2)
        add(" again", base: 21, revision: 22, connection: 2)
        text += " again"
        check(earlier + [asked, reply(text)], "reconnected")

        // Away and back, with the first thread's text arriving late both times.
        store.openThread(second)
        add(" late", base: 22, revision: 23, connection: 2)
        XCTAssertNil(store.openThread, "nothing of the first thread shows in the other")
        let other = [reply("Other", streaming: true)]
        store.handleThread(thread(other, revision: 24, id: second), connectionId: 2)
        add(" late", base: 24, revision: 25, connection: 2)
        XCTAssertEqual(store.openThread?.entries, other, "the same entry id in another thread")
        store.openThread(first)
        store.handleThreadAppend(append("!", to: "Other", base: 24, revision: 26, thread: second), connectionId: 2)
        XCTAssertNil(store.openThread)
        text += " meanwhile"
        store.handleThread(thread(earlier + [asked, reply(text)], revision: 27, id: first), connectionId: 2)
        add(" back", base: 27, revision: 28, connection: 2)
        text += " back"
        check(earlier + [asked, reply(text)], "back in the first thread")

        // Completed with other text than was streamed; what was still under way does not count.
        let final = reply("Corrected: zażółć 👩‍👩‍👧‍👦", streaming: false)
        store.handleThread(thread(earlier + [asked, final], revision: 29, id: first, working: false), connectionId: 2)
        add(" tail", base: 28, revision: 29, connection: 2)
        check(earlier + [asked, final], "completed")
        XCTAssertFalse(feed.orderForTest.contains("live"), "no Thinking row after the end")
        XCTAssertEqual(session.client.resyncs, 1, "nothing else asked for the thread again")
    }
}

extension ThreadFeedScrollTests {
    /// What the reply's own Copy action puts on the pasteboard, from the view on screen.
    private func copied(_ feed: ThreadFeedController) throws -> String {
        func actions(_ element: UIMenuElement) -> [UIAction] {
            (element as? UIMenu)?.children.flatMap(actions) ?? [element as? UIAction].compactMap { $0 }
        }
        func tree(_ view: UIView) -> [UIView] { [view] + view.subviews.flatMap(tree) }
        typealias Provider = @convention(block) ([UIMenuElement]) -> UIMenu?
        func find() -> UIAction? {
            for view in feed.scrollViewForTest.visibleCells.flatMap(tree) {
                for case let menu as UIContextMenuInteraction in view.interactions {
                    // On the first letters: beside short text there is no menu.
                    let start = CGPoint(x: 24, y: view.bounds.midY)
                    guard let shown = menu.delegate?.contextMenuInteraction(menu, configurationForMenuAtLocation: start),
                          let provider = shown.value(forKey: "actionProvider") else { continue }
                    let make = unsafeBitCast(provider as AnyObject, to: Provider.self)
                    if let copy = make([]).map(actions)?.first(where: { $0.title == "Copy" }) { return copy }
                }
            }
            return nil
        }
        let copy = try XCTUnwrap(find(), "a Copy action")
        UIPasteboard.general.string = nil
        copy.performWithSender(nil, target: nil)
        return try XCTUnwrap(UIPasteboard.general.string)
    }

    /// Text replaced by another spelling of itself, and nothing else in the thread changed: Swift
    /// calls the two equal, but the store, the row and Copy take the new one, and appends extend it.
    func testStreamingReplacementKeepsTheExactSpelling() throws {
        for (first, second) in [
            // Both three bytes long, then of two lengths.
            ("The unit \u{212b}", "The unit A\u{30a}"), ("The unit A\u{30a}", "The unit \u{212b}"),
            ("At the caf\u{e9}", "At the cafe\u{301}"), ("At the cafe\u{301}", "At the caf\u{e9}"),
        ] {
            let id = "thread-" + UUID().uuidString
            let start = String(first.prefix(4))
            let screen = try openScreen(thread([reply(start)], revision: 1, id: id))
            defer { screen.window.isHidden = true }
            let (store, feed) = (screen.store, screen.feed)
            func check(_ text: String, _ message: String, line: UInt = #line) throws {
                runFrames(0.05)
                XCTAssertEqual(scalars(store.openThread?.entries), scalars([reply(text)]), "\(message): the store", line: line)
                XCTAssertTrue(feed.isCurrentInViewForTest("e:reply"), "\(message): the row", line: line)
                XCTAssertEqual(Array(try copied(feed).unicodeScalars), Array(text.unicodeScalars), "\(message): Copy", line: line)
            }
            XCTAssertEqual(first, second, "equal as String")
            store.handleThreadAppend(append(String(first.dropFirst(4)), to: start, base: 1, revision: 2, thread: id), connectionId: 1)
            try check(first, "first")
            let drawn = feed.cellsDrawnForTest
            store.handleThread(thread([reply(second)], revision: 3, id: id), connectionId: 1)
            try check(second, "replaced")
            XCTAssertEqual(feed.cellsDrawnForTest, drawn + 1, "the row is drawn again")
            store.handleThreadAppend(append(" and on", to: second, base: 3, revision: 4, thread: id), connectionId: 1)
            try check(second + " and on", "appended")
            // The same thread again, byte for byte: only its revision counts.
            store.handleThread(thread([reply(second + " and on")], revision: 5, id: id), connectionId: 1)
            runFrames(0.05)
            XCTAssertEqual(feed.cellsDrawnForTest, drawn + 2, "nothing is drawn for an equal snapshot")
            store.handleThreadAppend(append(".", to: second + " and on", base: 5, revision: 6, thread: id), connectionId: 1)
            try check(second + " and on.", "appended to the equal snapshot")
            XCTAssertEqual(screen.session.client.resyncs, 0)
        }
    }
}

private final class StreamSession: ConnSession, @unchecked Sendable {
    let client = StreamCore(noHandle: .init())
    private(set) var connection: UInt64 = 1

    func reconnect(as next: UInt64) { connection = next }
    override func core() -> ConnCore? { client }
    override func state() -> FfiSessionState {
        FfiSessionState(revision: connection, connectionId: connection, phase: .live(status: .connected),
                        serverUrl: nil, environmentId: "fixture", offlineReady: false, showsOffline: false,
                        hasConnected: true, identityEpoch: 1, failedTries: 0, startRetries: 0, inGrace: false)
    }
    override func openThread(threadId: String) {}
    override func closeThread(threadId: String) {}
    override func publishedShell(connectionId: UInt64) -> FfiShellSnapshot? { nil }
}

private final class StreamCore: ConnCore, @unchecked Sendable {
    private(set) var resyncs = 0

    override func resyncThread(threadId: String) { resyncs += 1 }
    override func setHistoryAnchor(threadId: String, entryId: String?) {}
    override func composerLimits() -> FfiComposerLimits { .init(images: true, maxFileBytes: 1024) }
    override func setUploadHandlers(listener: FfiUploadListener, codec: FfiImageCodec) {}
    override func worktreeSetup(threadId: String) throws -> WorktreeSetupFeed { throw FfiError.Closed }
    override func modelPicker(target: FfiModelPickerTarget, query: String, toggled: [String],
                              pendingInstanceId: String?, pendingModel: String?) async -> FfiModelPicker {
        FfiModelPicker(loaded: true, selectedDriver: nil, selectedLabel: nil, selectedVersion: nil, selectedUpdateHint: nil,
                       editingRow: nil, sections: [], hasPending: false)
    }
}

private extension UIViewController {
    func firstDescendant<T: UIViewController>(_ type: T.Type) -> T? {
        for child in children {
            if let found = child as? T ?? child.firstDescendant(type) { return found }
        }
        return nil
    }
}

/// How often a row's content was sized and drawn, on whichever thread SwiftUI does it.
private final class RowWork: Sendable {
    private let counts = OSAllocatedUnfairLock(initialState: (sizes: 0, draws: 0))
    var sizes: Int { counts.withLock { $0.sizes } }
    var draws: Int { counts.withLock { $0.draws } }
    func sized() { counts.withLock { $0.sizes += 1 } }
    func drew() { counts.withLock { $0.draws += 1 } }
    func reset() { counts.withLock { $0 = (0, 0) } }
}

/// Counts the display's frames from its creation until `stop`.
@MainActor
private final class FrameCounter: NSObject {
    private(set) var count = 0
    private var link: CADisplayLink?

    override init() {
        super.init()
        link = CADisplayLink(target: self, selector: #selector(tick))
        link?.add(to: .main, forMode: .common)
    }

    /// The link holds its target until then.
    func stop() { link?.invalidate() }

    @objc private func tick() { count += 1 }
}

/// Passes one view through, counting each time SwiftUI asks for its size.
private struct CountedLayout: Layout {
    let work: RowWork

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        work.sized()
        return subviews[0].sizeThatFits(proposal)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        subviews[0].place(at: bounds.origin, proposal: ProposedViewSize(bounds.size))
    }
}

/// Behind a reply: a UIKit view with the text and the size the reply was drawn with.
private struct DrawnText: UIViewRepresentable {
    let text: String
    func makeUIView(context: Context) -> DrawnTextView { DrawnTextView() }
    func updateUIView(_ view: DrawnTextView, context: Context) { view.text = text }
}

private final class DrawnTextView: UIView {
    var text = ""
}

private extension UIView {
    func descendants<T: UIView>(_ type: T.Type) -> [T] {
        subviews.flatMap { ($0 as? T).map { [$0] } ?? $0.descendants(type) }
    }
}
