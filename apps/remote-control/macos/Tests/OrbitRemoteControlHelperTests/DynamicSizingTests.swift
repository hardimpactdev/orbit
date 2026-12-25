import CoreMedia
import CoreVideo
import ScreenCaptureKit
import VideoToolbox
import XCTest
@testable import OrbitRemoteControlHelper

/// Dynamic displays are captured at exact 2x, inside the request's bounds and the active
/// codec's pixel cap, and never streamed while they are not at a verified 2x.
final class DynamicSizingTests: XCTestCase {
    private static let h264Cap = 9_437_184
    private static let hevcCap = 35_651_584

    func testCodecPixelCaps() {
        XCTAssertEqual(StreamRequest.maxEncodedPixels(for: .h264), Self.h264Cap, "H.264 level 5.2")
        XCTAssertEqual(StreamRequest.maxEncodedPixels(for: .hevc), Self.hevcCap, "HEVC level 6.0")
    }

    func testServedRangeCoversXDRLandscapeAndStudioDisplayPortrait() {
        XCTAssertEqual(VirtualDisplayController.widthRange, 480...3072)
        XCTAssertEqual(VirtualDisplayController.heightRange, 480...2560)
        XCTAssertEqual(VirtualDisplayController.maxPixelsWide, 6144)
        XCTAssertEqual(VirtualDisplayController.maxPixelsHigh, 5120)
        XCTAssertEqual(StreamRequest.widthRange.upperBound, 6144)
        XCTAssertEqual(StreamRequest.heightRange.upperBound, 5120)
        XCTAssertTrue(VirtualDisplayController.clamp(width: 3008, height: 1692) == (3008, 1692))
        XCTAssertTrue(VirtualDisplayController.clamp(width: 1440, height: 2560) == (1440, 2560))
        XCTAssertTrue(VirtualDisplayController.clamp(width: 9000, height: 9000) == (3072, 2560))
        XCTAssertTrue(VirtualDisplayController.clamp(width: 10, height: 10) == (480, 480))
    }

    /// (1) HEVC keeps large Dynamic panels at their size, and encodes them at exactly 2x.
    func testHEVCEncodesLargeDynamicPanelsAtExact2x() throws {
        for (width, height) in [(1644, 1500), (3008, 1692), (1440, 2560), (3072, 2560)] {
            let request = try Self.dynamicRequest(width: width, height: height, codecs: [.hevc, .h264])
            XCTAssertEqual(request.target, .virtual(width: width, height: height), "\(width)x\(height) pt kept")
            let size = request.encodedSize(for: Self.retina(width, height), codec: .hevc)
            XCTAssertTrue(size == (2 * width, 2 * height), "\(width)x\(height) pt encodes at 2x, got \(size)")
        }
    }

    /// (2) H.264 shrinks the Dynamic display so its 2x pixels fit level 5.2, never resampling.
    func testH264ClampsDynamicPointsInsteadOfResampling() throws {
        let request = try Self.dynamicRequest(width: 1644, height: 1500, codecs: [.h264])
        guard case let .virtual(width, height) = request.target else { return XCTFail("expected a virtual target") }
        XCTAssertTrue((width, height) == (1608, 1466), "got \(width)x\(height)")
        XCTAssertLessThanOrEqual(4 * width * height, Self.h264Cap)
        let size = request.encodedSize(for: Self.retina(width, height), codec: .h264)
        XCTAssertTrue(size == (2 * width, 2 * height), "exact 2x, not 1.96x: \(size)")

        for (viewW, viewH) in [(3008, 1692), (1440, 2560), (3072, 2560), (1920, 1500)] {
            let fitted = try XCTUnwrap(Self.fit(viewW, viewH, codec: .h264))
            XCTAssertLessThanOrEqual(4 * fitted.width * fitted.height, Self.h264Cap, "\(viewW)x\(viewH)")
            XCTAssertEqual(fitted.width % 2, 0)
            XCTAssertEqual(fitted.height % 2, 0)
            XCTAssertEqual(
                Double(fitted.width) / Double(fitted.height), Double(viewW) / Double(viewH), accuracy: 0.01,
                "\(viewW)x\(viewH) keeps its aspect ratio"
            )
        }
        XCTAssertTrue(Self.fit(1280, 760, codec: .h264).map { $0 == (1280, 760) } ?? false, "small views untouched")
    }

    /// A Dynamic request whose bounds are below its view's 2x pixels gets the largest display
    /// that fits them at exactly 2x, not one streamed scaled down; an impossible one is refused.
    func testDynamicFitsTheRequestBoundsAtExact2x() throws {
        var configure = Self.dynamicConfigure(width: 3008, height: 1692)
        configure.maxWidth = 3840
        configure.maxHeight = 2160
        let request = try StreamRequest.default.applying(configure)
        guard case let .virtual(width, height) = request.target else { return XCTFail("expected a virtual target") }
        XCTAssertLessThanOrEqual(2 * width, 3840)
        XCTAssertLessThanOrEqual(2 * height, 2160)
        XCTAssertGreaterThanOrEqual(width, 1916, "the largest fit, not a token one: \(width)x\(height)")
        let size = request.encodedSize(for: Self.retina(width, height), codec: .hevc)
        XCTAssertTrue(size == (2 * width, 2 * height), "exact 2x, not 1.277x: \(size)")

        configure = Self.dynamicConfigure(width: 1280, height: 760)
        configure.maxWidth = 640
        configure.maxHeight = 400
        XCTAssertThrowsError(try StreamRequest.default.applying(configure), "below 480 pt at 2x is refused")
    }

    /// Bounds that shrink while a Dynamic display is in place resize it to fit, never resample.
    func testShrunkBoundsResizeTheDynamicDisplayInPlace() {
        let harness = Harness(owner: 20)
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 3008, height: 1692))
        }
        harness.drain()
        harness.queue.sync {
            harness.pipeline.reconfigure(ConfigureRequest(maxWidth: 3840, maxHeight: 2160))
        }
        harness.drain()

        XCTAssertEqual(harness.displays.acquired.count, 2, "\(harness.displays.acquired)")
        XCTAssertTrue(harness.displays.acquired.first.map { $0 == (3008, 1692) } ?? false)
        let last = harness.sink.configs.last
        XCTAssertEqual(last?.mode, .dynamic)
        XCTAssertLessThanOrEqual(last?.encodedWidth ?? .max, 3840)
        XCTAssertLessThanOrEqual(last?.encodedHeight ?? .max, 2160)
        harness.assertDynamicConfigsAreExact2x()
        XCTAssertTrue(harness.sink.errors.isEmpty, "\(harness.sink.errors)")
    }

    /// (4) Fixed capture stays inside the display's pixels and the active codec's cap.
    func testFixedCaptureKeepsDisplayAndCodecBounds() {
        var request = StreamRequest.default
        request.maxWidth = 6144
        request.maxHeight = 5120
        let xdr = DisplayGeometry(id: 1, logicalWidth: 3008, logicalHeight: 1692, pixelWidth: 6016, pixelHeight: 3384)
        let h264 = request.encodedSize(for: xdr, codec: .h264)
        XCTAssertLessThanOrEqual(h264.width * h264.height, Self.h264Cap)
        XCTAssertEqual(Double(h264.width) / Double(h264.height), 6016.0 / 3384.0, accuracy: 0.01)
        XCTAssertTrue(request.encodedSize(for: xdr, codec: .hevc) == (6016, 3384))

        let laptop = DisplayGeometry(id: 1, logicalWidth: 1440, logicalHeight: 900, pixelWidth: 2880, pixelHeight: 1800)
        XCTAssertTrue(request.encodedSize(for: laptop, codec: .hevc) == (2880, 1800), "never above the display")

        request.maxWidth = 2880
        request.maxHeight = 1800
        XCTAssertTrue(request.encodedSize(for: xdr, codec: .hevc) == (2880, 1620), "inside the request")
    }

    /// (3) HEVC fails on a large Dynamic display: H.264 takes over and the display shrinks to
    /// H.264's 2x size before any `config` or capture, so it is never encoded scaled.
    func testHEVCFailureShrinksDynamicDisplayForH264() {
        let harness = Harness(owner: 21, hevcOpens: false)
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1644, height: 1500))
        }
        harness.drain()

        XCTAssertTrue(
            harness.displays.acquired.map { "\($0.0)x\($0.1)" } == ["1644x1500", "1608x1466"],
            "\(harness.displays.acquired)"
        )
        let dynamic = harness.sink.configs.filter { $0.mode == .dynamic }
        XCTAssertEqual(dynamic.count, 1, "no config for the display H.264 could not encode at 2x")
        let config = dynamic.last
        XCTAssertEqual(config?.codec, .h264)
        XCTAssertEqual(config?.logicalWidth, 1608)
        XCTAssertEqual(config?.logicalHeight, 1466)
        XCTAssertEqual(config?.encodedWidth, 3216)
        XCTAssertEqual(config?.encodedHeight, 2932)
        XCTAssertEqual(config?.scale, 2)
        XCTAssertTrue(harness.opened.allSatisfy { $0.0 != .h264 || $0.1 * $0.2 <= Self.h264Cap }, "\(harness.opened)")
        XCTAssertTrue(harness.sink.errors.isEmpty, "\(harness.sink.errors)")
        harness.waitUntil("capture starts at the H.264 size") { harness.captures.starts.last.map { $0 == (3216, 2932) } ?? false }
    }

    /// HEVC opens: the large Dynamic display is kept and encoded at exactly 2x.
    func testHEVCKeepsLargeDynamicDisplayAt2x() {
        let harness = Harness(owner: 22)
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 3008, height: 1692))
        }
        harness.drain()

        XCTAssertTrue(harness.displays.acquired.map { "\($0.0)x\($0.1)" } == ["3008x1692"], "\(harness.displays.acquired)")
        let config = harness.sink.configs.last
        XCTAssertEqual(config?.mode, .dynamic)
        XCTAssertEqual(config?.codec, .hevc)
        XCTAssertEqual(config?.encodedWidth, 6016)
        XCTAssertEqual(config?.encodedHeight, 3384)
    }

    /// (5) A virtual display that does not settle at 2x still reports `virtual_display_failed`
    /// and keeps streaming the main display, without asking again.
    func testUnsettledVirtualDisplayReportsFailure() {
        let harness = Harness(owner: 23)
        harness.displays.failNext = .notSettled("display 7 is 1644x1500 pt, 1644x1500 px")
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1644, height: 1500))
        }
        harness.drain()

        XCTAssertEqual(harness.displays.acquired.count, 1)
        XCTAssertEqual(harness.sink.errors, ["virtual_display_failed"])
        XCTAssertTrue(harness.sink.configs.allSatisfy { $0.mode == .fixed }, "never a dynamic config")
    }

    /// A resize of a live Dynamic display that times out at 1x is never streamed: the error is
    /// reported, the virtual display released, and the main display streamed instead.
    func testResizeThatStaysAt1xReleasesTheVirtualDisplay() {
        let harness = Harness(owner: 24)
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1644, height: 1500))
        }
        harness.drain()
        XCTAssertEqual(harness.sink.configs.last?.mode, .dynamic)
        harness.waitUntil("the first stream runs") { harness.queue.sync { harness.pipeline.captureRunning } }

        harness.displays.failNext = .notSettled("display 7 is 1280x760 pt, 1280x760 px")
        harness.displays.failureLeaves1x = true
        harness.queue.sync {
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1280, height: 760))
        }
        harness.drain()

        XCTAssertEqual(harness.sink.errors, ["virtual_display_failed"])
        harness.assertDynamicConfigsAreExact2x()
        XCTAssertFalse(harness.sink.configs.contains { $0.logicalWidth == 1280 }, "no config for the 1x display")
        XCTAssertEqual(harness.sink.configs.last?.mode, .fixed, "the main display streams instead")
        harness.waitUntil("the main display streams") { harness.captures.starts.count == 2 && harness.captures.stops == 1 }
        // The main 1440x900 pt display, fitted into the last configure's 2560x1520 px bounds.
        XCTAssertEqual(harness.sink.configs.last.map { "\($0.encodedWidth)x\($0.encodedHeight)" }, "2432x1520")
        XCTAssertEqual(harness.captures.starts.map { "\($0.0)x\($0.1)" }.sorted(), ["2432x1520", "3288x3000"])
    }

    /// A resize is reversed while it settles (a sidebar opened and closed), and it times out at
    /// 1x: the display it left is never used. The size before it comes back on a fresh display
    /// verified at 2x, and only that one is configured and captured.
    func testReversedResizeThatTimesOutReverifiesTheDisplay() {
        let harness = Harness(owner: 26)
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1644, height: 1500))
        }
        harness.drain()
        harness.waitUntil("the first stream runs") { harness.queue.sync { harness.pipeline.captureRunning } }

        harness.displays.holdNext = true
        harness.displays.failNext = .notSettled("display is 1280x1500 pt, 1280x1500 px")
        harness.displays.failureLeaves1x = true
        harness.queue.sync {
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1280, height: 1500))
        }
        harness.drain()
        harness.queue.sync {
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1644, height: 1500))
        }
        harness.drain()
        XCTAssertEqual(harness.displays.acquired.count, 2, "the restore waits for the change under way")
        harness.displays.completePending()
        harness.drain()

        XCTAssertTrue(
            harness.displays.acquired.map { "\($0.0)x\($0.1)" } == ["1644x1500", "1280x1500", "1644x1500"],
            "\(harness.displays.acquired)"
        )
        XCTAssertEqual(harness.sink.errors, ["virtual_display_failed"])
        XCTAssertFalse(harness.sink.configs.contains { $0.logicalWidth == 1280 }, "no config for the 1x display")
        harness.assertDynamicConfigsAreExact2x()
        let last = harness.sink.configs.last
        XCTAssertEqual(last?.mode, .dynamic)
        XCTAssertEqual(last?.encodedWidth, 3288)
        XCTAssertEqual(last?.encodedHeight, 3000)
        harness.waitUntil("the fresh display streams") {
            harness.captures.starts.count == 2 && harness.captures.stops == 1
                && harness.queue.sync { harness.pipeline.captureRunning }
        }
        XCTAssertEqual(
            harness.captures.starts.map { "\($0.0)x\($0.1)" }, ["3288x3000", "3288x3000"],
            "the old stream stopped and the new one is on the verified display"
        )
        XCTAssertTrue(harness.opened.allSatisfy { $0.1 != 2560 && $0.1 != 1280 }, "no encoder for 1280x1500 at any scale: \(harness.opened)")
    }

    /// ScreenCaptureKit rejects the stream update after a live resize: a fresh stream starts at
    /// the new 2x size instead of encoding the old size resampled from the new display.
    func testRejectedStreamUpdateRestartsCaptureAtExact2x() {
        let harness = Harness(owner: 25)
        harness.queue.sync {
            harness.pipeline.applyConfigurationForTesting()
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 1920, height: 1080))
        }
        harness.drain()
        harness.waitUntil("the first stream runs") { harness.queue.sync { harness.pipeline.captureRunning } }
        XCTAssertTrue(harness.captures.starts.map { "\($0.0)x\($0.1)" } == ["3840x2160"], "\(harness.captures.starts)")

        harness.captures.failUpdates = true
        harness.queue.sync {
            harness.pipeline.reconfigure(Self.dynamicConfigure(width: 3008, height: 1692))
        }
        harness.drain()
        harness.waitUntil("a fresh stream runs") {
            harness.captures.starts.count == 2 && harness.captures.stops == 1
                && harness.queue.sync { harness.pipeline.captureRunning }
        }

        XCTAssertTrue(
            harness.captures.starts.map { "\($0.0)x\($0.1)" } == ["3840x2160", "6016x3384"],
            "\(harness.captures.starts)"
        )
        XCTAssertEqual(harness.captures.updates, 1)
        XCTAssertEqual(harness.captures.stops, 1, "the stuck stream is stopped")
        XCTAssertEqual(harness.sink.errors, ["capture_failed"])
        harness.assertDynamicConfigsAreExact2x()
        XCTAssertEqual(harness.sink.configs.last?.encodedWidth, 6016)
        XCTAssertTrue(
            harness.opened.map { "\($0.1)x\($0.2)" } == ["2880x1800", "3840x2160", "6016x3384"],
            "no encoder at the stuck 3840x2160 for the new display: \(harness.opened)"
        )
    }

    // MARK: Helpers

    private static func dynamicConfigure(width: UInt32, height: UInt32) -> ConfigureRequest {
        ConfigureRequest(
            maxWidth: 2 * width,
            maxHeight: 2 * height,
            fps: 60,
            mode: .dynamic,
            logicalWidth: width,
            logicalHeight: height,
            codecs: [.hevc, .h264]
        )
    }

    private static func dynamicRequest(width: Int, height: Int, codecs: [VideoCodec]) throws -> StreamRequest {
        var configure = dynamicConfigure(width: UInt32(width), height: UInt32(height))
        configure.codecs = codecs
        return try StreamRequest.default.applying(configure)
    }

    private static func fit(_ width: Int, _ height: Int, codec: VideoCodec) -> (width: Int, height: Int)? {
        StreamRequest.dynamicSize(width: width, height: height, codec: codec, maxWidth: 2 * width, maxHeight: 2 * height)
    }

    private static func retina(_ width: Int, _ height: Int) -> DisplayGeometry {
        DisplayGeometry(id: 7, logicalWidth: width, logicalHeight: height, pixelWidth: 2 * width, pixelHeight: 2 * height)
    }

    /// A pipeline with a fake virtual display, encoder and stream.
    private final class Harness {
        let queue: DispatchQueue
        let displays = FakeVirtualDisplays()
        let captures = FakeCaptures()
        let sink = RecordingSink()
        private(set) var opened: [(VideoCodec, Int, Int)] = []
        private(set) var pipeline: VideoPipeline!

        init(owner: Int, hevcOpens: Bool = true) {
            queue = DispatchQueue(label: "test.dynamic.\(owner)")
            let captures = captures
            pipeline = VideoPipeline(
                queue: queue,
                owner: owner,
                encoderFactory: { [unowned self] codec, width, height, _, _ in
                    opened.append((codec, width, height))
                    if codec == .hevc && !hevcOpens { return (nil, OSStatus(kVTCouldNotFindVideoEncoderErr)) }
                    return (StubEncoder(codec: codec), noErr)
                },
                displayProvider: displays.geometry,
                virtualDisplays: displays,
                captureFactory: { _, _ in FakeCapture(captures) }
            )
            pipeline.sink = sink
        }

        /// Runs what the queue has, and what that queued, a few rounds deep.
        func drain() {
            for _ in 0..<8 { queue.sync {} }
        }

        /// Waits for the async capture tasks, for at most 5 s.
        func waitUntil(_ what: String, _ condition: () -> Bool, file: StaticString = #filePath, line: UInt = #line) {
            let deadline = Date().addingTimeInterval(5)
            while !condition() {
                if Date() >= deadline { return XCTFail("timed out waiting until \(what)", file: file, line: line) }
                Thread.sleep(forTimeInterval: 0.005)
                drain()
            }
        }

        func assertDynamicConfigsAreExact2x(file: StaticString = #filePath, line: UInt = #line) {
            for config in sink.configs where config.mode == .dynamic {
                XCTAssertTrue(
                    config.encodedWidth == 2 * config.logicalWidth && config.encodedHeight == 2 * config.logicalHeight,
                    "dynamic config at exact 2x: \(config)", file: file, line: line
                )
            }
        }
    }

    private final class StubEncoder: FrameEncoder {
        let codec: VideoCodec
        let usingHardwareAcceleration = true
        init(codec: VideoCodec) { self.codec = codec }
        func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus { noErr }
        func invalidate() {}
    }

    private final class RecordingSink: VideoSink {
        var configs: [StreamConfig] = []
        var errors: [String] = []
        func pipelineSend(_ message: HelperMessage) {
            switch message {
            case let .config(config): configs.append(config)
            case let .error(code, _): errors.append(code)
            default: break
            }
        }
        func pipelineSend(_ kind: Connection.Kind, frame: Data) {}
        func pipelineDisplayWillChange() {}
        func pipelineFailed(_ reason: String) {}
    }

    /// What the fake streams were asked to do, from any thread.
    private final class FakeCaptures: @unchecked Sendable {
        private let lock = NSLock()
        private var _starts: [(Int, Int)] = []
        private var _updates = 0
        private var _stops = 0
        private var _failUpdates = false

        var starts: [(Int, Int)] { locked { _starts } }
        var updates: Int { locked { _updates } }
        var stops: Int { locked { _stops } }
        var failUpdates: Bool {
            get { locked { _failUpdates } }
            set { locked { _failUpdates = newValue } }
        }

        func started(_ configuration: SCStreamConfiguration) {
            locked { _starts.append((configuration.width, configuration.height)) }
        }

        func updated() -> Bool {
            locked {
                _updates += 1
                return !_failUpdates
            }
        }

        func stopped() { locked { _stops += 1 } }

        private func locked<T>(_ body: () -> T) -> T {
            lock.lock()
            defer { lock.unlock() }
            return body()
        }
    }

    private struct RejectedUpdate: Error {}

    private final class FakeCapture: DisplayCapture, @unchecked Sendable {
        private let captures: FakeCaptures
        init(_ captures: FakeCaptures) { self.captures = captures }

        func start(displayID: CGDirectDisplayID, configuration: SCStreamConfiguration, queue: DispatchQueue) async throws {
            captures.started(configuration)
        }

        func update(_ configuration: SCStreamConfiguration) async throws {
            if !captures.updated() { throw RejectedUpdate() }
        }

        func stop() async { captures.stopped() }
    }

    /// A virtual display at whatever size was last acquired, settling at once (or failing, or
    /// holding its result until `completePending`).
    private final class FakeVirtualDisplays: VirtualDisplays {
        /// Not a real display's id, so the main display never maps to it.
        static let id: CGDirectDisplayID = 0x7E57
        static let mainDisplay = DisplayGeometry(id: 1, logicalWidth: 1440, logicalHeight: 900, pixelWidth: 2880, pixelHeight: 1800)
        var acquired: [(Int, Int)] = []
        var released = 0
        var failNext: VirtualDisplayController.Failure?
        /// The next change completes only on `completePending`.
        var holdNext = false
        /// A failed resize leaves the display listed at the new size at 1x, as a HiDPI mode
        /// starts. (The controller removes it; this proves the pipeline never looks at it.)
        var failureLeaves1x = false
        private var pending: (() -> Void)?
        private var size: (width: Int, height: Int, scale: Int)?

        func acquire(
            owner: Int,
            width: Int,
            height: Int,
            completion: @escaping (Result<VirtualDisplayController.Ready, VirtualDisplayController.Failure>) -> Void
        ) {
            acquired.append((width, height))
            let finish = { [self] in
                if let failure = failNext {
                    failNext = nil
                    size = failureLeaves1x && size != nil ? (width, height, 1) : nil
                    return completion(.failure(failure))
                }
                size = (width, height, 2)
                completion(.success(VirtualDisplayController.Ready(displayID: Self.id, elapsed: 0)))
            }
            if holdNext {
                holdNext = false
                pending = finish
            } else {
                finish()
            }
        }

        func completePending() {
            let finish = pending
            pending = nil
            finish?()
        }

        func release(owner: Int, completion: (() -> Void)?) {
            if size != nil { released += 1 }
            size = nil
            completion?()
        }

        func releaseAll(completion: @escaping () -> Void) {
            release(owner: 0, completion: completion)
        }

        func whenIdle(_ body: @escaping () -> Void) { body() }

        func geometry(_ id: CGDirectDisplayID) -> DisplayGeometry? {
            guard id == Self.id, let size else { return Self.mainDisplay }
            return DisplayGeometry(
                id: id,
                logicalWidth: size.width,
                logicalHeight: size.height,
                pixelWidth: size.scale * size.width,
                pixelHeight: size.scale * size.height
            )
        }
    }
}
