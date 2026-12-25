import CoreMedia
import CoreVideo
import ScreenCaptureKit
import VideoToolbox
import XCTest
@testable import OrbitRemoteControlHelper

/// Video recovers on the main display or ends the session; the first epoch waits for the
/// client's `configure`.
final class PipelineRecoveryTests: XCTestCase {
    private static let main = DisplayGeometry(id: 1, logicalWidth: 1440, logicalHeight: 900, pixelWidth: 2880, pixelHeight: 1800)
    private static let virtualID: CGDirectDisplayID = 0x7E58

    /// VideoToolbox invalidated the main display's session: the encoder is rebuilt in place
    /// once, with a fresh epoch; a second failure before any frame closes the connection.
    func testInvalidatedSessionOnMainRebuildsOnceThenCloses() {
        let harness = Harness()
        harness.queue.sync { harness.pipeline.applyConfigurationForTesting() }
        XCTAssertEqual(harness.opened.count, 1)
        let invalid = VideoEncoder.Output.failed(OSStatus(kVTInvalidSessionErr))

        harness.queue.sync { harness.pipeline.deliverEncodedForTesting(invalid, epoch: harness.pipeline.epoch) }
        harness.drain()
        XCTAssertEqual(harness.opened.count, 2, "rebuilt in place")
        XCTAssertEqual(harness.sink.configs.map(\.epoch), [1, 2], "a fresh epoch for the new encoder")
        XCTAssertEqual(harness.sink.configs.last?.mode, .fixed)
        XCTAssertTrue(harness.sink.failures.isEmpty)

        harness.queue.sync { harness.pipeline.deliverEncodedForTesting(invalid, epoch: harness.pipeline.epoch) }
        harness.drain()
        XCTAssertEqual(harness.opened.count, 2, "no second rebuild")
        XCTAssertEqual(harness.sink.failures.count, 1, "the connection closes: \(harness.sink.failures)")
    }

    /// An encoder that cannot be created on the main display ends the session at once.
    func testNoEncoderOnMainClosesTheConnection() {
        let harness = Harness(opens: false)
        harness.queue.sync { harness.pipeline.applyConfigurationForTesting() }
        harness.drain()
        XCTAssertEqual(harness.sink.failures.count, 1)
    }

    /// Capture that stops after its last restart ends the session on the main display.
    func testCaptureRestartExhaustionClosesTheConnection() {
        let harness = Harness()
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(ConfigureRequest(mode: .fixed))
        }
        harness.waitUntil("capture starts") { harness.captures.onStop != nil }
        harness.queue.sync { harness.pipeline.exhaustCaptureRestartsForTesting() }
        harness.captures.onStop?("the display went away")
        harness.drain()
        XCTAssertEqual(harness.sink.failures.count, 1)
    }

    /// A stream that played and then stopped restarts; restarts that throw (ScreenCaptureKit
    /// cannot get the display) count against the same budget, and running out closes the
    /// connection instead of leaving a session without capture.
    func testThrowingRestartsAfterPlayingCloseTheConnection() {
        let harness = Harness()
        harness.pipeline.captureRestartDelay = .milliseconds(5)
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(ConfigureRequest(mode: .fixed))
        }
        harness.waitUntil("capture plays") { harness.pipeline.captureRunning }
        harness.captures.failStarts = true
        harness.captures.onStop?("the display went away")
        harness.waitUntil("the session closes") { !harness.sink.failures.isEmpty }
        XCTAssertEqual(harness.captures.starts, 1 + VideoPipeline.maxCaptureRestarts, "each restart was tried")
        XCTAssertEqual(harness.sink.failures.count, 1)
    }

    /// Capture out of restarts on a virtual display closes the connection too.
    func testCaptureExhaustionOnDynamicClosesTheConnection() {
        let harness = Harness()
        harness.queue.sync { harness.pipeline.start(captureAllowed: true) }
        harness.drain()
        harness.queue.sync {
            harness.pipeline.reconfigure(ConfigureRequest(
                maxWidth: 3200, maxHeight: 2000, fps: 60, mode: .dynamic,
                logicalWidth: 1600, logicalHeight: 1000, codecs: [.hevc, .h264]
            ))
        }
        harness.waitUntil("capture plays") { harness.pipeline.captureRunning }
        XCTAssertEqual(harness.sink.configs.last?.mode, .dynamic)
        harness.queue.sync { harness.pipeline.exhaustCaptureRestartsForTesting() }
        harness.captures.onStop?("the display went away")
        harness.waitUntil("the session closes") { !harness.sink.failures.isEmpty }
        harness.queue.sync { harness.pipeline.stop() }
    }

    /// A Dynamic `configure` right after `start` is the first epoch: no epoch, encoder or
    /// stream on the main display before it.
    func testCaptureWaitsForTheFirstConfigure() {
        let harness = Harness()
        harness.queue.sync { harness.pipeline.start(captureAllowed: true) }
        harness.drain()
        XCTAssertTrue(harness.sink.configs.isEmpty, "nothing before the client's configure")
        XCTAssertTrue(harness.opened.isEmpty)
        harness.queue.sync {
            harness.pipeline.reconfigure(ConfigureRequest(
                maxWidth: 3200, maxHeight: 2000, fps: 60, mode: .dynamic,
                logicalWidth: 1600, logicalHeight: 1000, codecs: [.hevc, .h264]
            ))
        }
        harness.waitUntil("the first config") { !harness.sink.configs.isEmpty }
        XCTAssertEqual(harness.sink.configs.count, 1, "\(harness.sink.configs)")
        XCTAssertEqual(harness.sink.configs.first?.mode, .dynamic)
        XCTAssertEqual(harness.sink.configs.first?.codec, .hevc)
        XCTAssertEqual(harness.opened.map(\.0), [.hevc], "one encoder, for the requested codec")
        harness.queue.sync { harness.pipeline.stop() }
    }

    /// Without a `configure`, capture starts on the main display in H.264 after 250 ms.
    func testWithoutAConfigureCaptureStartsOnMainAfter250ms() {
        let harness = Harness()
        let started = Date()
        harness.queue.sync { harness.pipeline.start(captureAllowed: true) }
        harness.waitUntil("the fallback config") { !harness.sink.configs.isEmpty }
        XCTAssertGreaterThanOrEqual(Date().timeIntervalSince(started), 0.24)
        XCTAssertEqual(harness.sink.configs.first?.mode, .fixed)
        XCTAssertEqual(harness.sink.configs.first?.codec, .h264)
        harness.queue.sync { harness.pipeline.stop() }
    }

    // MARK: Fakes

    private final class Harness {
        let queue = DispatchQueue(label: "test.recovery")
        let displays = Displays()
        let captures = Captures()
        let sink = Sink()
        private(set) var opened: [(VideoCodec, Int, Int)] = []
        private(set) var pipeline: VideoPipeline!

        init(opens: Bool = true) {
            let captures = captures
            let displays = displays
            pipeline = VideoPipeline(
                queue: queue,
                owner: 30,
                encoderFactory: { [unowned self] codec, width, height, _, _ in
                    opened.append((codec, width, height))
                    return opens ? (Encoder(codec: codec), noErr) : (nil, OSStatus(kVTCouldNotFindVideoEncoderErr))
                },
                displayProvider: { displays.geometry($0) },
                virtualDisplays: displays,
                captureFactory: { _, onStop in captures.make(onStop) }
            )
            pipeline.sink = sink
        }

        func drain() {
            for _ in 0..<8 { queue.sync {} }
        }

        func waitUntil(_ what: String, _ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line) {
            let deadline = Date().addingTimeInterval(5)
            while !condition() {
                if Date() >= deadline { return XCTFail("timed out waiting until \(what)", file: file, line: line) }
                Thread.sleep(forTimeInterval: 0.005)
                drain()
            }
        }
    }

    private final class Encoder: FrameEncoder {
        let codec: VideoCodec
        let usingHardwareAcceleration = true
        init(codec: VideoCodec) { self.codec = codec }
        func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus { noErr }
        func invalidate() {}
    }

    private final class Sink: VideoSink {
        var configs: [StreamConfig] = []
        var failures: [String] = []
        func pipelineSend(_ message: HelperMessage) {
            if case let .config(config) = message { configs.append(config) }
        }
        func pipelineSend(_ kind: Connection.Kind, frame: Data) {}
        func pipelineDisplayWillChange() {}
        func pipelineFailed(_ reason: String) { failures.append(reason) }
    }

    private struct NoDisplay: Error {}

    private final class Captures: @unchecked Sendable {
        private let lock = NSLock()
        private var stop: ((String) -> Void)?
        private var _starts = 0
        private var _failStarts = false

        var onStop: ((String) -> Void)? { locked { stop } }
        var starts: Int { locked { _starts } }
        var failStarts: Bool {
            get { locked { _failStarts } }
            set { locked { _failStarts = newValue } }
        }

        func make(_ onStop: @escaping (String) -> Void) -> DisplayCapture {
            locked { stop = onStop }
            return Capture(self)
        }

        /// Counts a start; true when it should throw.
        func started() -> Bool {
            locked {
                _starts += 1
                return _failStarts
            }
        }

        private func locked<T>(_ body: () -> T) -> T {
            lock.lock()
            defer { lock.unlock() }
            return body()
        }
    }

    private final class Capture: DisplayCapture, @unchecked Sendable {
        private let captures: Captures
        init(_ captures: Captures) { self.captures = captures }

        func start(displayID: CGDirectDisplayID, configuration: SCStreamConfiguration, queue: DispatchQueue) async throws {
            if captures.started() { throw NoDisplay() }
        }

        func update(_ configuration: SCStreamConfiguration) async throws {}
        func stop() async {}
    }

    /// The main display, and a virtual one at 2x of whatever size was acquired.
    private final class Displays: VirtualDisplays {
        private var size: (width: Int, height: Int)?

        func acquire(
            owner: Int,
            width: Int,
            height: Int,
            completion: @escaping (Result<VirtualDisplayController.Ready, VirtualDisplayController.Failure>) -> Void
        ) {
            size = (width, height)
            completion(.success(VirtualDisplayController.Ready(displayID: PipelineRecoveryTests.virtualID, elapsed: 0)))
        }

        func release(owner: Int, completion: (() -> Void)?) {
            size = nil
            completion?()
        }

        func releaseAll(completion: @escaping () -> Void) { release(owner: 0, completion: completion) }

        func whenIdle(_ body: @escaping () -> Void) { body() }

        func geometry(_ id: CGDirectDisplayID) -> DisplayGeometry? {
            guard id == PipelineRecoveryTests.virtualID, let size else { return PipelineRecoveryTests.main }
            return DisplayGeometry(
                id: id, logicalWidth: size.width, logicalHeight: size.height,
                pixelWidth: 2 * size.width, pixelHeight: 2 * size.height
            )
        }
    }
}
