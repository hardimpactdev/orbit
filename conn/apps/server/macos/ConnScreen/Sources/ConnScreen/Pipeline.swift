import CoreMedia
import CoreVideo
import Foundation

/// Where the pipeline's messages and frames go. Called on the pipeline's queue.
protocol VideoSink: AnyObject {
    func pipelineSend(_ message: HelperMessage)
    /// A complete frame, length prefix included.
    func pipelineSend(_ kind: Connection.Kind, frame: Data)
}

/// Captures the main display and encodes it, for one session.
///
/// Everything runs on `queue`, which is also the SCStream's sample queue. Each configuration
/// has an epoch and its own encoder. After a (re)configuration the sink gets `config`, then
/// the `avcC` record, then an IDR; frames of an older epoch or size are dropped.
final class VideoPipeline: @unchecked Sendable {
    static let minForcedKeyFrameGapNanos: UInt64 = 250_000_000
    static let maxCaptureRestarts = 3

    let queue: DispatchQueue
    weak var sink: VideoSink?

    // Guarded by `queue`.
    private(set) var epoch: UInt64 = 0
    private var request = StreamRequest.default
    private var display: MainDisplay?
    private var encodedWidth = 0
    private var encodedHeight = 0
    private var active = false
    private var captureAllowed = false
    private var encoder: H264Encoder?
    private var capture: ScreenCapture?
    private var captureGeneration = 0
    private var captureRunning = false
    private var captureRestarts = 0
    /// The newest complete frame, re-encoded on a keyframe request when the screen is idle.
    private var latest: CVPixelBuffer?
    private var lastPTS = CMTime.invalid
    private var forceKeyFrame = false
    private var awaitingKeyFrame = true
    private var needAvcC = true
    private var lastAvcC: Data?
    private var lastForcedKeyFrame: UInt64?
    private var keyFrameDeferred = false
    private var encodeFailures = 0

    init(queue: DispatchQueue) {
        self.queue = queue
    }

    /// Sends the first `config` and starts capture when it is allowed. Without capture the
    /// `config` still gives the geometry and epoch that input needs.
    func start(captureAllowed: Bool) {
        guard !active else { return }
        active = true
        self.captureAllowed = captureAllowed
        applyConfiguration()
        if captureAllowed { startCapture() }
    }

    /// Applies a `configure`: a new epoch, encoder and `config`, then an `avcC` and an IDR.
    func reconfigure(maxWidth: UInt32?, maxHeight: UInt32?, fps: UInt32?) {
        guard active else { return }
        request = request.applying(maxWidth: maxWidth, maxHeight: maxHeight, fps: fps)
        applyConfiguration()
        pushCaptureConfiguration()
    }

    /// Asks for an IDR, at most one each 250 ms; a request inside that gap runs at its end.
    func requestKeyframe() {
        guard active, captureAllowed else { return }
        let now = DispatchTime.now().uptimeNanoseconds
        if let last = lastForcedKeyFrame, now &- last < Self.minForcedKeyFrameGapNanos {
            guard !keyFrameDeferred else { return }
            keyFrameDeferred = true
            let wait = Self.minForcedKeyFrameGapNanos - (now &- last)
            queue.asyncAfter(deadline: .now() + .nanoseconds(Int(wait))) { [weak self] in
                guard let self else { return }
                self.keyFrameDeferred = false
                self.requestKeyframe()
            }
            return
        }
        lastForcedKeyFrame = now
        forceKeyFrame = true
        if let latest { encode(latest) }
    }

    /// Stops capture and drops the encoder, so an idle helper uses no CPU.
    func stop() {
        guard active else { return }
        active = false
        captureGeneration += 1
        captureRunning = false
        if let capture {
            Task { await capture.stop() }
        }
        capture = nil
        encoder?.invalidate()
        encoder = nil
        latest = nil
    }

    // MARK: Configuration

    private var currentConfig: StreamConfig? {
        guard let display else { return nil }
        return StreamConfig(
            epoch: epoch,
            displayID: display.id,
            logicalWidth: UInt32(clamping: display.logicalWidth),
            logicalHeight: UInt32(clamping: display.logicalHeight),
            encodedWidth: UInt32(clamping: encodedWidth),
            encodedHeight: UInt32(clamping: encodedHeight),
            scale: display.scale
        )
    }

    private func applyConfiguration() {
        guard let display = MainDisplay.current() else {
            sink?.pipelineSend(.error(code: "no_display", message: "no main display"))
            return
        }
        self.display = display
        let size = request.encodedSize(for: display)
        if size.width != encodedWidth || size.height != encodedHeight {
            latest = nil
        }
        encodedWidth = size.width
        encodedHeight = size.height
        epoch += 1
        let epochNow = epoch

        encoder?.invalidate()
        encoder = nil
        if captureAllowed {
            let next = H264Encoder(width: size.width, height: size.height, fps: request.fps) { [weak self] output in
                guard let self else { return }
                self.queue.async { self.encoded(output, epoch: epochNow) }
            }
            let status = next.open()
            if status == noErr {
                encoder = next
                lastPTS = .invalid
                encodeFailures = 0
            } else {
                connLog("could not create the H.264 encoder (OSStatus \(status))")
                sink?.pipelineSend(.error(code: "encoder_failed", message: "could not create the H.264 encoder (OSStatus \(status))"))
            }
        }
        forceKeyFrame = true
        awaitingKeyFrame = true
        needAvcC = true
        if let config = currentConfig {
            connLog("epoch \(epochNow): \(encodedWidth)x\(encodedHeight) at \(request.fps) fps")
            sink?.pipelineSend(.config(config))
        }
        if let latest { encode(latest) }
    }

    // MARK: Capture

    private func startCapture() {
        guard active, let display else { return }
        captureGeneration += 1
        let generation = captureGeneration
        let capture = ScreenCapture(
            onFrame: { [weak self] pixelBuffer in
                self?.captured(pixelBuffer, generation: generation)
            },
            onStop: { [weak self] reason in
                guard let self else { return }
                self.queue.async { self.captureStopped(reason, generation: generation) }
            }
        )
        self.capture = capture
        let started = (encodedWidth, encodedHeight, request.fps)
        let configuration = ScreenCapture.configuration(width: started.0, height: started.1, fps: started.2)
        let displayID = display.id
        let queue = self.queue
        Task { [weak self] in
            do {
                try await capture.start(displayID: displayID, configuration: configuration, queue: queue)
                queue.async { [weak self] in
                    guard let self, self.active, generation == self.captureGeneration else {
                        Task { await capture.stop() }
                        return
                    }
                    self.captureRunning = true
                    connLog("capture started")
                    if (self.encodedWidth, self.encodedHeight, self.request.fps) != started {
                        self.pushCaptureConfiguration()
                    }
                }
            } catch {
                let message = String(describing: error)
                queue.async { [weak self] in
                    guard let self, self.active, generation == self.captureGeneration else { return }
                    self.capture = nil
                    connLog("capture failed: \(message)")
                    self.sink?.pipelineSend(.error(code: "capture_failed", message: message))
                }
            }
        }
    }

    private func pushCaptureConfiguration() {
        guard active, captureRunning, let capture else { return }
        let configuration = ScreenCapture.configuration(width: encodedWidth, height: encodedHeight, fps: request.fps)
        let generation = captureGeneration
        let queue = self.queue
        Task { [weak self] in
            do {
                try await capture.update(configuration)
            } catch {
                let message = String(describing: error)
                queue.async { [weak self] in
                    guard let self, self.active, generation == self.captureGeneration else { return }
                    connLog("capture reconfiguration failed: \(message)")
                    self.sink?.pipelineSend(.error(code: "capture_failed", message: message))
                }
            }
        }
    }

    private func captureStopped(_ reason: String, generation: Int) {
        guard active, generation == captureGeneration else { return }
        captureRunning = false
        capture = nil
        connLog("capture stopped: \(reason)")
        sink?.pipelineSend(.error(code: "capture_stopped", message: reason))
        guard captureRestarts < Self.maxCaptureRestarts else { return }
        captureRestarts += 1
        queue.asyncAfter(deadline: .now() + .seconds(2)) { [weak self] in
            guard let self, self.active, self.capture == nil else { return }
            self.startCapture()
        }
    }

    /// A complete frame from the stream, on `queue`.
    private func captured(_ pixelBuffer: CVPixelBuffer, generation: Int) {
        guard active, generation == captureGeneration else { return }
        // Frames of the previous size still arrive until the stream applies a new size.
        guard CVPixelBufferGetWidth(pixelBuffer) == encodedWidth,
              CVPixelBufferGetHeight(pixelBuffer) == encodedHeight
        else {
            return
        }
        latest = pixelBuffer
        encode(pixelBuffer)
    }

    // MARK: Encoding

    /// Encodes a frame, as an IDR when one is due. Timestamps come from the host clock and
    /// always increase, so a re-encoded frame gets a fresh one.
    private func encode(_ pixelBuffer: CVPixelBuffer) {
        guard let encoder else { return }
        var pts = CMClockGetTime(CMClockGetHostTimeClock())
        if lastPTS.isValid && CMTimeCompare(pts, lastPTS) <= 0 {
            pts = CMTimeAdd(lastPTS, CMTime(value: 1, timescale: 1000))
        }
        lastPTS = pts
        let force = forceKeyFrame
        let status = encoder.encode(pixelBuffer, pts: pts, forceKeyFrame: force)
        if status == noErr {
            if force { forceKeyFrame = false }
        } else {
            noteEncodeFailure(status)
        }
    }

    private func encoded(_ output: H264Encoder.Output, epoch frameEpoch: UInt64) {
        guard active, frameEpoch == epoch else { return }
        switch output {
        case let .failed(status):
            noteEncodeFailure(status)
            forceKeyFrame = true
        case .dropped:
            if awaitingKeyFrame { forceKeyFrame = true }
        case let .frame(frame):
            if frame.isKeyFrame {
                guard let format = frame.format, let record = AvcConfig.record(from: format) else {
                    noteEncodeFailure(nil)
                    forceKeyFrame = true
                    return
                }
                if needAvcC || record != lastAvcC {
                    guard let avcFrame = Framing.frame(.avcConfig, payload: record) else { return }
                    sink?.pipelineSend(.avcConfig, frame: avcFrame)
                    lastAvcC = record
                    needAvcC = false
                }
                awaitingKeyFrame = false
                sink?.pipelineSend(.keyFrame, frame: frame.frame)
            } else {
                guard !awaitingKeyFrame else {
                    forceKeyFrame = true
                    return
                }
                sink?.pipelineSend(.deltaFrame, frame: frame.frame)
            }
        }
    }

    /// Logs and reports the first few failures of an encoder, not every frame's.
    private func noteEncodeFailure(_ status: OSStatus?) {
        encodeFailures += 1
        guard encodeFailures <= 3 else { return }
        let detail = status.map { "OSStatus \($0)" } ?? "no SPS and PPS in the IDR's format"
        connLog("encoding failed: \(detail)")
        sink?.pipelineSend(.error(code: "encode_failed", message: "encoding failed: \(detail)"))
    }
}
