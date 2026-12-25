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

    private func makeController(width: CGFloat = 390, height: CGFloat = 844) -> (UIWindow, ThreadFeedController) {
        let chrome = FeedChrome()
        let controller = ThreadFeedController(chrome: chrome)
        let window = UIWindow(frame: CGRect(x: 0, y: 0, width: width, height: height))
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
}
