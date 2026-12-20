import CoreMedia
import XCTest
@testable import ConnScreen

final class CaptureConfigurationTests: XCTestCase {
    func testConfigurationHidesGuestCursorAndUsesRequestedFrameInterval() {
        let config = ScreenCapture.configuration(width: 2880, height: 1800, fps: 60)
        XCTAssertFalse(config.showsCursor)
        XCTAssertEqual(config.width, 2880)
        XCTAssertEqual(config.height, 1800)
        XCTAssertEqual(config.minimumFrameInterval, CMTime(value: 1, timescale: 60))
    }

    func testDefaultStreamRequestTargets60FPS() {
        XCTAssertEqual(StreamRequest.default.fps, 60)
    }
}
