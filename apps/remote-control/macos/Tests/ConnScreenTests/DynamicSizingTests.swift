import CoreMedia
import CoreVideo
import VideoToolbox
import XCTest
@testable import ConnScreen

/// Dynamic displays are captured at exact 2x, inside the active codec's pixel cap.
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
    func testHEVCEncodesLargeDynamicPanelsAtExact2x() {
        for (width, height) in [(1644, 1500), (3008, 1692), (1440, 2560), (3072, 2560)] {
            let request = Self.dynamicRequest(width: width, height: height, codecs: [.hevc, .h264])
            XCTAssertEqual(request.target, .virtual(width: width, height: height), "\(width)x\(height) pt kept")
            let size = request.encodedSize(for: Self.retina(width, height), codec: .hevc)
            XCTAssertTrue(size == (2 * width, 2 * height), "\(width)x\(height) pt encodes at 2x, got \(size)")
        }
    }

    /// (2) H.264 shrinks the Dynamic display so its 2x pixels fit level 5.2, never resampling.
    func testH264ClampsDynamicPointsInsteadOfResampling() {
        let request = Self.dynamicRequest(width: 1644, height: 1500, codecs: [.h264])
        guard case let .virtual(width, height) = request.target else { return XCTFail("expected a virtual target") }
        XCTAssertTrue((width, height) == (1608, 1466), "got \(width)x\(height)")
        XCTAssertLessThanOrEqual(4 * width * height, Self.h264Cap)
        let size = request.encodedSize(for: Self.retina(width, height), codec: .h264)
        XCTAssertTrue(size == (2 * width, 2 * height), "exact 2x, not 1.96x: \(size)")

        for (viewW, viewH) in [(3008, 1692), (1440, 2560), (3072, 2560), (1920, 1500)] {
            let fitted = StreamRequest.dynamicSize(width: viewW, height: viewH, codec: .h264)
            XCTAssertLessThanOrEqual(4 * fitted.width * fitted.height, Self.h264Cap, "\(viewW)x\(viewH)")
            XCTAssertEqual(fitted.width % 2, 0)
            XCTAssertEqual(fitted.height % 2, 0)
            XCTAssertEqual(
                Double(fitted.width) / Double(fitted.height), Double(viewW) / Double(viewH), accuracy: 0.01,
                "\(viewW)x\(viewH) keeps its aspect ratio"
            )
        }
        XCTAssertTrue(StreamRequest.dynamicSize(width: 1280, height: 760, codec: .h264) == (1280, 760), "small views untouched")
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
        let displays = FakeVirtualDisplays()
        let sink = RecordingSink()
        var opened: [(VideoCodec, Int, Int)] = []
        let queue = DispatchQueue(label: "test.dynamic.hevc-fallback")
        let pipeline = VideoPipeline(
            queue: queue,
            owner: 21,
            encoderFactory: { codec, width, height, _, _ in
                opened.append((codec, width, height))
                if codec == .hevc { return (nil, OSStatus(kVTCouldNotFindVideoEncoderErr)) }
                return (StubEncoder(codec: codec), noErr)
            },
            displayProvider: displays.geometry,
            virtualDisplays: displays
        )
        pipeline.sink = sink
        queue.sync {
            pipeline.applyConfigurationForTesting(startsCapture: false)
            pipeline.reconfigure(Self.dynamicConfigure(width: 1644, height: 1500))
        }
        Self.drain(queue)

        XCTAssertTrue(displays.acquired.map { "\($0.0)x\($0.1)" } == ["1644x1500", "1608x1466"], "\(displays.acquired)")
        let dynamic = sink.configs.filter { $0.mode == .dynamic }
        XCTAssertEqual(dynamic.count, 1, "no config for the display H.264 could not encode at 2x")
        let config = try? XCTUnwrap(dynamic.last)
        XCTAssertEqual(config?.codec, .h264)
        XCTAssertEqual(config?.logicalWidth, 1608)
        XCTAssertEqual(config?.logicalHeight, 1466)
        XCTAssertEqual(config?.encodedWidth, 3216)
        XCTAssertEqual(config?.encodedHeight, 2932)
        XCTAssertEqual(config?.scale, 2)
        XCTAssertTrue(opened.allSatisfy { $0.0 != .h264 || $0.1 * $0.2 <= Self.h264Cap }, "\(opened)")
        XCTAssertTrue(sink.errors.isEmpty, "\(sink.errors)")
    }

    /// HEVC opens: the large Dynamic display is kept and encoded at exactly 2x.
    func testHEVCKeepsLargeDynamicDisplayAt2x() {
        let displays = FakeVirtualDisplays()
        let sink = RecordingSink()
        let queue = DispatchQueue(label: "test.dynamic.hevc")
        let pipeline = VideoPipeline(
            queue: queue,
            owner: 22,
            encoderFactory: { codec, _, _, _, _ in (StubEncoder(codec: codec), noErr) },
            displayProvider: displays.geometry,
            virtualDisplays: displays
        )
        pipeline.sink = sink
        queue.sync {
            pipeline.applyConfigurationForTesting(startsCapture: false)
            pipeline.reconfigure(Self.dynamicConfigure(width: 3008, height: 1692))
        }
        Self.drain(queue)

        XCTAssertTrue(displays.acquired.map { "\($0.0)x\($0.1)" } == ["3008x1692"], "\(displays.acquired)")
        let config = sink.configs.last
        XCTAssertEqual(config?.mode, .dynamic)
        XCTAssertEqual(config?.codec, .hevc)
        XCTAssertEqual(config?.encodedWidth, 6016)
        XCTAssertEqual(config?.encodedHeight, 3384)
    }

    /// (5) A virtual display that does not settle at 2x still reports `virtual_display_failed`
    /// and keeps streaming the display in place, without asking again.
    func testUnsettledVirtualDisplayReportsFailure() {
        let displays = FakeVirtualDisplays()
        displays.failure = .notSettled("display 7 is 1644x1500 pt, 1644x1500 px")
        let sink = RecordingSink()
        let queue = DispatchQueue(label: "test.dynamic.not-settled")
        let pipeline = VideoPipeline(
            queue: queue,
            owner: 23,
            encoderFactory: { codec, _, _, _, _ in (StubEncoder(codec: codec), noErr) },
            displayProvider: displays.geometry,
            virtualDisplays: displays
        )
        pipeline.sink = sink
        queue.sync {
            pipeline.applyConfigurationForTesting(startsCapture: false)
            pipeline.reconfigure(Self.dynamicConfigure(width: 1644, height: 1500))
        }
        Self.drain(queue)

        XCTAssertEqual(displays.acquired.count, 1)
        XCTAssertEqual(sink.errors, ["virtual_display_failed"])
        XCTAssertTrue(sink.configs.allSatisfy { $0.mode == .fixed }, "never a dynamic config")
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

    private static func dynamicRequest(width: Int, height: Int, codecs: [VideoCodec]) -> StreamRequest {
        var configure = dynamicConfigure(width: UInt32(width), height: UInt32(height))
        configure.codecs = codecs
        return StreamRequest.default.applying(configure)
    }

    private static func retina(_ width: Int, _ height: Int) -> DisplayGeometry {
        DisplayGeometry(id: 7, logicalWidth: width, logicalHeight: height, pixelWidth: 2 * width, pixelHeight: 2 * height)
    }

    /// Runs what the queue has, and what that queued, a few rounds deep.
    private static func drain(_ queue: DispatchQueue) {
        for _ in 0..<8 { queue.sync {} }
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
    }

    /// A virtual display at whatever size was last acquired, settling at once (or failing).
    private final class FakeVirtualDisplays: VirtualDisplays {
        static let id: CGDirectDisplayID = 7
        static let mainDisplay = DisplayGeometry(id: 1, logicalWidth: 1440, logicalHeight: 900, pixelWidth: 2880, pixelHeight: 1800)
        var acquired: [(Int, Int)] = []
        var failure: VirtualDisplayController.Failure?
        private var size: (Int, Int)?

        func acquire(
            owner: Int,
            width: Int,
            height: Int,
            completion: @escaping (Result<VirtualDisplayController.Ready, VirtualDisplayController.Failure>) -> Void
        ) {
            acquired.append((width, height))
            if let failure { return completion(.failure(failure)) }
            size = (width, height)
            completion(.success(VirtualDisplayController.Ready(displayID: Self.id, elapsed: 0)))
        }

        func release(owner: Int, completion: (() -> Void)?) {
            size = nil
            completion?()
        }

        func whenIdle(_ body: @escaping () -> Void) { body() }

        func geometry(_ id: CGDirectDisplayID) -> DisplayGeometry? {
            guard id == Self.id, let (width, height) = size else { return Self.mainDisplay }
            return DisplayGeometry(id: id, logicalWidth: width, logicalHeight: height, pixelWidth: 2 * width, pixelHeight: 2 * height)
        }
    }
}
