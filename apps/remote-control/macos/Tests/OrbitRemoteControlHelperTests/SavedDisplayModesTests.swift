import CoreGraphics
import XCTest
@testable import OrbitRemoteControlHelper

final class SavedDisplayModesTests: XCTestCase {
    private struct FakeMode: Equatable {
        let width: Int
        let height: Int
        let pixelWidth: Int
        let pixelHeight: Int
    }

    func testCapturesOnceAndIgnoresSecondCaptureWhileActive() {
        var store = SavedDisplayModes<FakeMode>()
        let original = FakeMode(width: 1440, height: 900, pixelWidth: 2880, pixelHeight: 1800)
        let mirrored = FakeMode(width: 1920, height: 2000, pixelWidth: 1920, pixelHeight: 2000)

        store.captureIfNeeded(displays: [1]) { id in
            id == 1 ? original : nil
        }
        XCTAssertTrue(store.isCaptured)
        XCTAssertEqual(store.entries.map(\.id), [1])
        XCTAssertEqual(store.entries.map(\.mode), [original])

        // A second capture while the virtual display is active (for example after mirroring or a
        // dynamic resize) must not overwrite the original physical mode or record the virtual one.
        var queried = false
        store.captureIfNeeded(displays: [1, 2]) { _ in
            queried = true
            return mirrored
        }
        XCTAssertFalse(queried)
        XCTAssertEqual(store.entries.map(\.id), [1])
        XCTAssertEqual(store.entries.map(\.mode), [original])

        let restored = store.take()
        XCTAssertEqual(restored.map(\.id), [1])
        XCTAssertEqual(restored.map(\.mode), [original])
        XCTAssertFalse(store.isCaptured)
        XCTAssertTrue(store.entries.isEmpty)
        XCTAssertTrue(store.take().isEmpty)
    }

    func testAllowsFreshCaptureAfterReleaseOrClear() {
        var store = SavedDisplayModes<FakeMode>()
        let first = FakeMode(width: 1440, height: 900, pixelWidth: 2880, pixelHeight: 1800)
        let second = FakeMode(width: 1680, height: 1050, pixelWidth: 3360, pixelHeight: 2100)

        store.captureIfNeeded(displays: [1]) { _ in first }
        store.clear()
        XCTAssertFalse(store.isCaptured)
        XCTAssertTrue(store.entries.isEmpty)

        store.captureIfNeeded(displays: [1]) { _ in second }
        let restored = store.take()
        XCTAssertEqual(restored.map(\.mode), [second])
    }

    func testEmptyHeadlessCaptureDoesNotRecaptureVirtualDisplay() {
        var store = SavedDisplayModes<FakeMode>()
        let virtualMode = FakeMode(width: 960, height: 1000, pixelWidth: 1920, pixelHeight: 2000)

        store.captureIfNeeded(displays: []) { _ in virtualMode }
        XCTAssertTrue(store.isCaptured)
        XCTAssertTrue(store.entries.isEmpty)

        store.captureIfNeeded(displays: [2]) { _ in virtualMode }
        XCTAssertTrue(store.take().isEmpty)
    }
}
