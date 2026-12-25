import CoreMedia
import XCTest
@testable import OrbitRemoteControlHelper

final class CaptureConfigurationTests: XCTestCase {
    func testConfigurationHidesGuestCursorAndUsesRequestedFrameInterval() {
        let config = ScreenCapture.configuration(width: 2880, height: 1800, fps: 60)
        XCTAssertFalse(config.showsCursor)
        XCTAssertEqual(config.width, 2880)
        XCTAssertEqual(config.height, 1800)
        XCTAssertEqual(config.minimumFrameInterval, ScreenCapture.captureInterval(fps: 60))
    }

    func testCaptureIntervalValues() {
        XCTAssertEqual(ScreenCapture.captureInterval(fps: 60).seconds * 1_000, 12.67, accuracy: 0.005)
        XCTAssertEqual(ScreenCapture.captureInterval(fps: 30).seconds * 1_000, 29.33, accuracy: 0.005)
        XCTAssertEqual(ScreenCapture.captureInterval(fps: 120).seconds * 1_000, 4.33, accuracy: 0.005)
        XCTAssertEqual(ScreenCapture.captureInterval(fps: 240), CMTime(value: 1, timescale: 480))
    }

    func testCaptureRateMatchesRequestOnCommonDisplays() {
        let interval60 = ScreenCapture.captureInterval(fps: 60)
        let interval30 = ScreenCapture.captureInterval(fps: 30)
        XCTAssertEqual(captureRate(hz: 60, interval: interval60), 60)
        XCTAssertEqual(captureRate(hz: 120, interval: interval60), 60, accuracy: 1)
        XCTAssertEqual(captureRate(hz: 60, interval: interval30), 30, accuracy: 1)
        XCTAssertEqual(captureRate(hz: 120, interval: interval30), 30, accuracy: 1)
    }

    func testTodaysIntervalDropsFramesOnAJittery60HzDisplay() {
        let oldInterval = CMTime(value: 1, timescale: 60)
        XCTAssertLessThan(captureRate(hz: 60, interval: oldInterval), 60)
    }

    // Model ScreenCaptureKit's minimum interval with repeatable ±1.5 ms arrival jitter.
    private func captureRate(hz: Int, interval: CMTime) -> Double {
        let seconds = 10
        var lastAccepted = -Double.infinity
        var accepted = 0
        for frame in 0..<(hz * seconds) {
            let jitter = 0.0015 * sin(Double(frame))
            let arrival = Double(frame) / Double(hz) + jitter
            if arrival - lastAccepted >= interval.seconds {
                lastAccepted = arrival
                accepted += 1
            }
        }
        return Double(accepted) / Double(seconds)
    }

    func testDefaultStreamRequestTargets60FPS() {
        XCTAssertEqual(StreamRequest.default.fps, 60)
    }
}
