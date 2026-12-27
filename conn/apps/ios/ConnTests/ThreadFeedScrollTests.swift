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

    /// Lets SwiftUI and Core Animation commit frames, as between two flushes.
    private func runFrames(_ seconds: TimeInterval = 0.04) {
        RunLoop.main.run(until: Date(timeIntervalSinceNow: seconds))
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
        for code in [false, true] {
            let name = code ? "inline code" : "plain text"
            let (window, controller) = makeController(scene: scene)
            defer { window.isHidden = true }
            let cv = controller.scrollViewForTest
            let cacheID = "reentry-" + UUID().uuidString
            let history = makeRows(1...8, height: 300)
            var text = replyLine(0, code: code)
            var lines = 1
            var running = true
            func render() {
                controller.update(rows: history + [replyRow(text, cacheID: cacheID)] + (running ? [liveRow] : []),
                                  bottomPadding: 38)
                runFrames()
            }
            func grow() {
                text += replyLine(lines, code: code)
                lines += 1
                render()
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

/// How often a row's content was sized and drawn, on whichever thread SwiftUI does it.
private final class RowWork: Sendable {
    private let counts = OSAllocatedUnfairLock(initialState: (sizes: 0, draws: 0))
    var sizes: Int { counts.withLock { $0.sizes } }
    var draws: Int { counts.withLock { $0.draws } }
    func sized() { counts.withLock { $0.sizes += 1 } }
    func drew() { counts.withLock { $0.draws += 1 } }
    func reset() { counts.withLock { $0 = (0, 0) } }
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
