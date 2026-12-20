import XCTest
@testable import ConnScreen

final class CaptureConfigurationTests: XCTestCase {
    func testConfigurationHidesGuestCursor() {
        let config = ScreenCapture.configuration(width: 2880, height: 1800, fps: 30)
        XCTAssertFalse(config.showsCursor)
        XCTAssertEqual(config.width, 2880)
        XCTAssertEqual(config.height, 1800)
    }
}
