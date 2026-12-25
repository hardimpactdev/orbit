import CoreMedia
import CoreVideo
import ScreenCaptureKit
import VideoToolbox
import XCTest
@testable import OrbitRemoteControlHelper

/// `pause` stops capture and encoding but keeps the display, the virtual one too; nothing
/// restarts video while paused; `resume` applies what was asked meanwhile and sends a fresh
/// `config`, decoder record and keyframe.
final class PauseResumeTests: XCTestCase {
    /// Pausing stops the stream, the encoder and the stats timer and refuses input, but the
    /// virtual display stays.
    func testPauseStopsCaptureAndEncodingButKeepsTheVirtualDisplay() {
        let harness = Harness(owner: 40)
        harness.startDynamic(width: 800, height: 600)
        XCTAssertTrue(harness.queue.sync { harness.pipeline.statsTimerRunningForTesting })
        let opened = harness.encoders.count

        harness.queue.sync { harness.pipeline.pause() }
        harness.waitUntil("the stream stops") { harness.captures.stops == 1 }
        harness.queue.sync {
            XCTAssertTrue(harness.pipeline.paused)
            XCTAssertFalse(harness.pipeline.captureRunning)
            XCTAssertFalse(harness.pipeline.statsTimerRunningForTesting, "no stats while paused")
            XCTAssertFalse(harness.pipeline.admitsInput, "input is ignored while paused")
        }
        XCTAssertEqual(harness.encoders.count, opened, "no new encoder")
        XCTAssertTrue(harness.encoders.allSatisfy(\.invalidated), "the encoder is gone")
        XCTAssertEqual(harness.displays.released, 0, "the virtual display stays")
        XCTAssertEqual(harness.displays.acquired.count, 1)
    }

    /// While paused, a keyframe request, a late captured frame, a stream that stops (and its
    /// 2 s restart) and a display change that ends change nothing: no frame, no stream, no
    /// `config`.
    func testNothingRestartsVideoWhilePaused() {
        let harness = Harness(owner: 41)
        harness.pipeline.captureRestartDelay = .milliseconds(5)
        harness.startDynamic(width: 800, height: 600)
        // A resize is still running on the display controller when the pause comes.
        harness.displays.holdNext = true
        harness.queue.sync { harness.pipeline.reconfigure(Harness.dynamic(width: 1000, height: 700)) }
        harness.drain()
        let stopOldStream = harness.captures.onStop
        harness.queue.sync { harness.pipeline.pause() }
        harness.drain()
        let starts = harness.captures.starts.count
        let configs = harness.sink.configs.count
        let frames = harness.sink.frames

        harness.queue.sync {
            harness.pipeline.requestKeyframe()
            harness.pipeline.deliverCapturedForTesting(Harness.pixelBuffer(width: 1600, height: 1200))
        }
        stopOldStream?("the display went away")
        harness.displays.completePending()
        Thread.sleep(forTimeInterval: 0.05)
        harness.drain()

        XCTAssertEqual(harness.captures.starts.count, starts, "no stream starts while paused")
        XCTAssertEqual(harness.sink.configs.count, configs, "no config while paused")
        XCTAssertEqual(harness.sink.frames, frames, "no video while paused")
        XCTAssertEqual(harness.displays.acquired.count, 2, "the running change finished, nothing more")
        XCTAssertEqual(harness.displays.released, 0)

        // The resize finished during the pause: resuming settles on it.
        harness.queue.sync { harness.pipeline.resume() }
        harness.waitUntil("capture runs again") { harness.queue.sync { harness.pipeline.captureRunning } }
        XCTAssertEqual(harness.displays.acquired.count, 2, "no second display change")
        XCTAssertEqual(harness.sink.configs.last?.logicalWidth, 1000)
        XCTAssertEqual(harness.sink.configs.last?.logicalHeight, 700)
    }

    /// A `configure` for another size while paused is only recorded; `resume` moves the
    /// virtual display to it (`advanceDisplay`) before the new epoch.
    func testResizeWhilePausedIsAppliedOnResume() {
        let harness = Harness(owner: 42)
        harness.startDynamic(width: 800, height: 600)
        harness.queue.sync { harness.pipeline.pause() }
        harness.queue.sync { harness.pipeline.reconfigure(Harness.dynamic(width: 1000, height: 700)) }
        harness.drain()
        XCTAssertEqual(harness.displays.acquired.count, 1, "queued, not applied")
        let epoch = harness.sink.configs.last?.epoch ?? 0

        harness.queue.sync { harness.pipeline.resume() }
        harness.waitUntil("capture runs again") { harness.queue.sync { harness.pipeline.captureRunning } }
        XCTAssertTrue(harness.displays.acquired.last.map { $0 == (1000, 700) } ?? false, "\(harness.displays.acquired)")
        let config = harness.sink.configs.last
        XCTAssertEqual(config?.epoch, epoch + 1, "one new epoch, for the new size")
        XCTAssertEqual(config?.mode, .dynamic)
        XCTAssertEqual(config?.logicalWidth, 1000)
        XCTAssertEqual(config?.encodedWidth, 2000)
        XCTAssertTrue(harness.queue.sync { harness.pipeline.admitsInput })
    }

    /// A mode change while paused (back to the Mac's own display) releases the virtual display
    /// on resume, not before.
    func testModeChangeWhilePausedIsAppliedOnResume() {
        let harness = Harness(owner: 43)
        harness.startDynamic(width: 800, height: 600)
        harness.queue.sync { harness.pipeline.pause() }
        harness.queue.sync { harness.pipeline.reconfigure(ConfigureRequest(mode: .fixed)) }
        harness.drain()
        XCTAssertEqual(harness.displays.released, 0, "queued, not applied")

        harness.queue.sync { harness.pipeline.resume() }
        harness.waitUntil("capture runs again") { harness.queue.sync { harness.pipeline.captureRunning } }
        XCTAssertEqual(harness.displays.released, 1)
        XCTAssertEqual(harness.sink.configs.last?.mode, .fixed)
    }

    /// Resuming with nothing queued settles on the display in place: no display change, a new
    /// epoch with a new encoder and stream, and the stats timer again.
    func testUnchangedResumeSettlesOnTheDisplayInPlace() {
        let harness = Harness(owner: 44)
        harness.startDynamic(width: 800, height: 600)
        let starts = harness.captures.starts.count
        let opened = harness.encoders.count
        let epoch = harness.sink.configs.last?.epoch ?? 0
        harness.queue.sync { harness.pipeline.pause() }
        harness.queue.sync { harness.pipeline.resume() }
        harness.waitUntil("capture runs again") { harness.queue.sync { harness.pipeline.captureRunning } }

        XCTAssertEqual(harness.displays.acquired.count, 1, "no display change")
        XCTAssertEqual(harness.displays.released, 0)
        XCTAssertEqual(harness.sink.configs.last?.epoch, epoch + 1)
        XCTAssertEqual(harness.sink.configs.last?.logicalWidth, 800)
        XCTAssertEqual(harness.encoders.count, opened + 1, "a fresh encoder")
        XCTAssertEqual(harness.captures.starts.count, starts + 1, "a fresh stream")
        harness.queue.sync {
            XCTAssertTrue(harness.pipeline.statsTimerRunningForTesting)
            XCTAssertTrue(harness.pipeline.admitsInput)
        }
    }

    /// The viewer that resumes decodes at once: `config`, then the decoder record, then a
    /// keyframe, from a real encoder.
    func testResumeSendsConfigThenDecoderRecordThenKeyframe() {
        let harness = Harness(owner: 45, realEncoder: true)
        harness.queue.sync { harness.pipeline.start(captureAllowed: true) }
        harness.queue.sync {
            harness.pipeline.reconfigure(ConfigureRequest(maxWidth: 640, maxHeight: 400, fps: 30, mode: .fixed, codecs: [.h264]))
        }
        harness.waitUntil("the first keyframe") { harness.sink.events.contains("key") }
        harness.queue.sync { harness.pipeline.pause() }
        harness.drain()
        let before = harness.sink.events.count

        harness.queue.sync { harness.pipeline.resume() }
        harness.waitUntil("the resumed keyframe") { harness.sink.events.dropFirst(before).contains("key") }
        let resumed = Array(harness.sink.events.dropFirst(before))
        XCTAssertEqual(Array(resumed.prefix(3)), ["config", "avc", "key"], "\(resumed)")
        harness.queue.sync { harness.pipeline.stop() }
    }

    /// Ending the session while paused gives the Mac its own display back.
    func testStopWhilePausedReleasesTheVirtualDisplay() {
        let harness = Harness(owner: 46)
        harness.startDynamic(width: 800, height: 600)
        harness.queue.sync { harness.pipeline.pause() }
        XCTAssertEqual(harness.displays.released, 0)
        harness.queue.sync { harness.pipeline.stop() }
        XCTAssertEqual(harness.displays.released, 1)
        XCTAssertFalse(harness.queue.sync { harness.pipeline.paused })
        // A late resume of the ended session does nothing.
        let starts = harness.captures.starts.count
        harness.queue.sync { harness.pipeline.resume() }
        harness.drain()
        XCTAssertEqual(harness.captures.starts.count, starts)
    }

    // MARK: Fakes

    private final class Harness {
        let queue: DispatchQueue
        let displays = Displays()
        let captures = Captures()
        let sink = Sink()
        private(set) var encoders: [Encoder] = []
        private(set) var pipeline: VideoPipeline!

        init(owner: Int, realEncoder: Bool = false) {
            queue = DispatchQueue(label: "test.pause.\(owner)")
            let captures = captures
            let displays = displays
            pipeline = VideoPipeline(
                queue: queue,
                owner: owner,
                encoderFactory: { [unowned self] codec, width, height, fps, output in
                    let real = realEncoder
                        ? VideoEncoder(width: width, height: height, fps: fps, codec: codec, preferHardware: false, output: output)
                        : nil
                    if let real, real.open() != noErr { return (nil, OSStatus(kVTCouldNotFindVideoEncoderErr)) }
                    let encoder = Encoder(codec: codec, real: real)
                    encoders.append(encoder)
                    return (encoder, noErr)
                },
                displayProvider: { displays.geometry($0) },
                virtualDisplays: displays,
                captureFactory: { onFrame, onStop in captures.make(onFrame: onFrame, onStop: onStop) }
            )
            pipeline.sink = sink
        }

        static func dynamic(width: UInt32, height: UInt32) -> ConfigureRequest {
            ConfigureRequest(
                maxWidth: 2 * width, maxHeight: 2 * height, fps: 60, mode: .dynamic,
                logicalWidth: width, logicalHeight: height, codecs: [.h264]
            )
        }

        static func pixelBuffer(width: Int, height: Int) -> CVPixelBuffer {
            var buffer: CVPixelBuffer?
            CVPixelBufferCreate(
                kCFAllocatorDefault, width, height, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, nil, &buffer
            )
            return buffer!
        }

        /// A running stream on a virtual display of this size.
        func startDynamic(width: UInt32, height: UInt32, file: StaticString = #filePath, line: UInt = #line) {
            queue.sync { pipeline.start(captureAllowed: true) }
            queue.sync { pipeline.reconfigure(Self.dynamic(width: width, height: height)) }
            waitUntil("the stream runs", file: file, line: line) { queue.sync { pipeline.captureRunning } }
            XCTAssertEqual(sink.configs.last?.mode, .dynamic, file: file, line: line)
        }

        func drain() {
            for _ in 0..<8 { queue.sync {} }
        }

        func waitUntil(_ what: String, file: StaticString = #filePath, line: UInt = #line, _ condition: () -> Bool) {
            let deadline = Date().addingTimeInterval(5)
            while !condition() {
                if Date() >= deadline { return XCTFail("timed out waiting until \(what)", file: file, line: line) }
                Thread.sleep(forTimeInterval: 0.005)
                drain()
            }
        }
    }

    /// Counts its invalidation; with a real encoder behind it, encodes for real.
    private final class Encoder: FrameEncoder {
        let codec: VideoCodec
        let usingHardwareAcceleration = true
        private let real: VideoEncoder?
        private(set) var invalidated = false

        init(codec: VideoCodec, real: VideoEncoder?) {
            self.codec = codec
            self.real = real
        }

        func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus {
            real?.encode(pixelBuffer, pts: pts, forceKeyFrame: forceKeyFrame) ?? noErr
        }

        func invalidate() {
            invalidated = true
            real?.invalidate()
        }
    }

    /// What the pipeline sent, in order, on the pipeline's queue.
    private final class Sink: VideoSink {
        private let lock = NSLock()
        private var _events: [String] = []
        private var _configs: [StreamConfig] = []

        var events: [String] { locked { _events } }
        var configs: [StreamConfig] { locked { _configs } }
        var frames: Int { locked { _events.filter { $0 != "config" && !$0.hasPrefix("error") }.count } }

        func pipelineSend(_ message: HelperMessage) {
            locked {
                switch message {
                case let .config(config):
                    _configs.append(config)
                    _events.append("config")
                case let .error(code, _): _events.append("error:\(code)")
                default: break
                }
            }
        }

        func pipelineSend(_ kind: Connection.Kind, frame: Data) {
            locked {
                switch kind {
                case .avcConfig: _events.append("avc")
                case .keyFrame: _events.append("key")
                case .deltaFrame: _events.append("delta")
                case .json: break
                }
            }
        }

        func pipelineDisplayWillChange() {}
        func pipelineFailed(_ reason: String) { locked { _events.append("failed") } }

        private func locked<T>(_ body: () -> T) -> T {
            lock.lock()
            defer { lock.unlock() }
            return body()
        }
    }

    /// Fake streams: each one delivers a frame of its configured size when it starts.
    private final class Captures: @unchecked Sendable {
        private let lock = NSLock()
        private var _starts: [(Int, Int)] = []
        private var _stops = 0
        private var _onStop: ((String) -> Void)?

        var starts: [(Int, Int)] { locked { _starts } }
        var stops: Int { locked { _stops } }
        var onStop: ((String) -> Void)? { locked { _onStop } }

        func make(onFrame: @escaping (CVPixelBuffer) -> Void, onStop: @escaping (String) -> Void) -> DisplayCapture {
            locked { _onStop = onStop }
            return Capture(self, onFrame: onFrame)
        }

        func started(_ size: (Int, Int)) { locked { _starts.append(size) } }
        func stopped() { locked { _stops += 1 } }

        private func locked<T>(_ body: () -> T) -> T {
            lock.lock()
            defer { lock.unlock() }
            return body()
        }
    }

    private final class Capture: DisplayCapture, @unchecked Sendable {
        private let captures: Captures
        private let onFrame: (CVPixelBuffer) -> Void

        init(_ captures: Captures, onFrame: @escaping (CVPixelBuffer) -> Void) {
            self.captures = captures
            self.onFrame = onFrame
        }

        func start(displayID: CGDirectDisplayID, configuration: SCStreamConfiguration, queue: DispatchQueue) async throws {
            captures.started((configuration.width, configuration.height))
            let frame = Harness.pixelBuffer(width: configuration.width, height: configuration.height)
            let onFrame = onFrame
            queue.async { onFrame(frame) }
        }

        func update(_ configuration: SCStreamConfiguration) async throws {}
        func stop() async { captures.stopped() }
    }

    /// The main display, and a virtual one at 2x of whatever size was last acquired, settling
    /// at once or on `completePending`.
    private final class Displays: VirtualDisplays {
        static let id: CGDirectDisplayID = 0x7E59
        static let main = DisplayGeometry(id: 1, logicalWidth: 1440, logicalHeight: 900, pixelWidth: 2880, pixelHeight: 1800)
        private let lock = NSLock()
        private var _acquired: [(Int, Int)] = []
        private var _released = 0
        private var _holdNext = false
        private var pending: (() -> Void)?
        private var size: (width: Int, height: Int)?

        var acquired: [(Int, Int)] { locked { _acquired } }
        var released: Int { locked { _released } }
        var holdNext: Bool {
            get { locked { _holdNext } }
            set { locked { _holdNext = newValue } }
        }

        func acquire(
            owner: Int,
            width: Int,
            height: Int,
            completion: @escaping (Result<VirtualDisplayController.Ready, VirtualDisplayController.Failure>) -> Void
        ) {
            let finish = { [self] in
                locked { size = (width, height) }
                completion(.success(VirtualDisplayController.Ready(displayID: Self.id, elapsed: 0)))
            }
            let hold: Bool = locked {
                _acquired.append((width, height))
                let hold = _holdNext
                _holdNext = false
                if hold { pending = finish }
                return hold
            }
            if !hold { finish() }
        }

        func completePending() {
            let finish: (() -> Void)? = locked {
                defer { pending = nil }
                return pending
            }
            finish?()
        }

        func release(owner: Int, completion: (() -> Void)?) {
            locked {
                if size != nil { _released += 1 }
                size = nil
            }
            completion?()
        }

        func releaseAll(completion: @escaping () -> Void) { release(owner: 0, completion: completion) }

        func whenIdle(_ body: @escaping () -> Void) { body() }

        func geometry(_ id: CGDirectDisplayID) -> DisplayGeometry? {
            locked {
                guard id == Self.id, let size else { return Self.main }
                return DisplayGeometry(
                    id: id, logicalWidth: size.width, logicalHeight: size.height,
                    pixelWidth: 2 * size.width, pixelHeight: 2 * size.height
                )
            }
        }

        private func locked<T>(_ body: () -> T) -> T {
            lock.lock()
            defer { lock.unlock() }
            return body()
        }
    }
}
