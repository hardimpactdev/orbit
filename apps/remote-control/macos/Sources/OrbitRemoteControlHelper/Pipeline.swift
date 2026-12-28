import CoreMedia
import CoreVideo
import Foundation
import VideoToolbox

/// Minimal interface `VideoPipeline` needs from its encoder (real `VideoEncoder` or test stub).
protocol FrameEncoder: AnyObject {
    var codec: VideoCodec { get }
    var usingHardwareAcceleration: Bool { get }
    func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus
    func invalidate()
}

extension VideoEncoder: FrameEncoder {}

/// Where the pipeline's messages and frames go. Called on the pipeline's queue.
protocol VideoSink: AnyObject {
    func pipelineSend(_ message: HelperMessage)
    /// A complete frame, length prefix included.
    func pipelineSend(_ kind: Connection.Kind, frame: Data)
    /// A display change starts: input held for the old layout must be released now.
    func pipelineDisplayWillChange()
    /// Video cannot recover in this session: the encoder failed again after its rebuild, or
    /// capture used up its restarts. The connection should close so the viewer reconnects to
    /// a fresh session instead of watching a frozen picture.
    func pipelineFailed(_ reason: String)
}

/// Keeps at most one frame in flight in the encoder. While a frame is in flight,
/// only the newest captured frame is kept pending and any older pending frame is dropped.
struct FrameGuard<Frame> {
    private(set) var inFlight = false
    private var pending: Frame?

    enum Action {
        case encodeNow(Frame)
        case queued(droppedPrevious: Bool)
    }

    mutating func submit(_ frame: Frame) -> Action {
        if !inFlight {
            inFlight = true
            return .encodeNow(frame)
        }
        let dropped = pending != nil
        pending = frame
        return .queued(droppedPrevious: dropped)
    }

    /// Encodes `frame` immediately when idle, or queues it if nothing is pending yet.
    mutating func enqueueIfIdle(_ frame: Frame) -> Frame? {
        if !inFlight {
            inFlight = true
            return frame
        }
        if pending == nil {
            pending = frame
        }
        return nil
    }

    /// Finishes the in-flight frame and returns the pending frame to encode next, if any.
    mutating func finish() -> Frame? {
        if let next = pending {
            pending = nil
            inFlight = true
            return next
        }
        inFlight = false
        return nil
    }

    mutating func cancelInFlight() {
        inFlight = false
    }

    mutating func reset() {
        inFlight = false
        pending = nil
    }
}

/// Per-second stream metrics logged to stderr (`orbit-remote-control-helper.log`).
struct StreamMetrics {
    private(set) var framesOut = 0
    private(set) var encodeMs: [Double] = []
    private(set) var guardDropped = 0
    private(set) var keyframesSent = 0
    private(set) var outputBytes = 0
    private var windowStartNanos: UInt64

    init(startNanos: UInt64 = DispatchTime.now().uptimeNanoseconds) {
        self.windowStartNanos = startNanos
    }

    mutating func recordFrame(payloadBytes: Int, encodeNanos: UInt64, isKeyFrame: Bool) {
        framesOut += 1
        encodeMs.append(Double(encodeNanos) / 1_000_000.0)
        if isKeyFrame { keyframesSent += 1 }
        outputBytes += payloadBytes
    }

    mutating func recordGuardDrop() {
        guardDropped += 1
    }

    mutating func flushSummary(nowNanos: UInt64, hardwareEncoder: Bool, codec: VideoCodec) -> String? {
        defer {
            framesOut = 0
            encodeMs.removeAll(keepingCapacity: true)
            guardDropped = 0
            keyframesSent = 0
            outputBytes = 0
            windowStartNanos = nowNanos
        }
        guard framesOut > 0 else { return nil }
        let elapsedSeconds = max(Double(nowNanos &- windowStartNanos) / 1_000_000_000.0, 1e-6)
        let fps = Double(framesOut) / elapsedSeconds
        let mbps = Double(outputBytes) * 8.0 / (elapsedSeconds * 1_000_000.0)
        let sorted = encodeMs.sorted()
        let p50 = Self.percentile(sorted, 0.50)
        let p95 = Self.percentile(sorted, 0.95)
        return String(
            format: "stats: codec=%@ fps=%.1f encode_p50_ms=%.1f encode_p95_ms=%.1f dropped=%d keyframes=%d mbps=%.2f hw=%@",
            codec.rawValue, fps, p50, p95, guardDropped, keyframesSent, mbps, hardwareEncoder ? "true" : "false"
        )
    }

    static func percentile(_ sorted: [Double], _ q: Double) -> Double {
        guard !sorted.isEmpty else { return 0.0 }
        let rank = Int(ceil(Double(sorted.count) * q)) - 1
        let index = min(sorted.count - 1, max(0, rank))
        return sorted[index]
    }
}

/// Captures a display and encodes it, for one session.
///
/// Everything runs on `queue`, which is also the SCStream's sample queue. Each configuration
/// has an epoch and its own encoder. After a (re)configuration the sink gets `config`, then
/// the `avcC` record, then an IDR; frames of an older epoch or size are dropped. Every IDR,
/// also one forced by `request_keyframe`, comes right after its `avcC`, so a client that lost
/// the first one can still decode it.
///
/// The display is the main one (`fixed`) or the shared virtual display sized to the client's
/// view (`dynamic`). Display changes and capture updates each run one at a time. A `configure`
/// that arrives during one only records the request, and the newest is applied when it ends,
/// so a panel dragged through many sizes ends at the last one without a `config` for each.
/// Resizing the virtual display keeps its id, so the running stream is only reconfigured;
/// switching between the main and the virtual display starts a fresh stream on the other one.
/// If a capture update fails, a fresh stream starts at the encoder's size, so frames are never
/// resampled to a size the stream is stuck at.
///
/// A dynamic display is only ever streamed at exactly 2x: its size fits the request's bounds
/// and the open encoder's level (else it is resized first), frames are dropped while it
/// changes, and a change that fails gives the Mac its own display back.
///
/// Input is refused (`acceptsInput`) from the start of a display change until the `config` of
/// the display in place is out, and the sink releases held input when a change starts. When
/// video fails for good (no encoder, encoding keeps failing, capture cannot start, restarts
/// used up), the virtual display is released, so the Mac gets its own display back instead of
/// mirroring one that nobody sees.
///
/// `pause` stops capture and encoding but keeps the display in place, the virtual one too, so
/// a parked viewer costs no CPU and `resume` needs no new display. While paused nothing
/// restarts capture or changes the display: keyframe requests are ignored and a `configure`
/// is only recorded. `resume` applies it, moving to another display or size when it names one
/// and otherwise settling on the display in place, so the client gets a fresh `config`, decoder
/// record and keyframe either way. `stop` releases the display whether paused or not.
final class VideoPipeline: @unchecked Sendable {
    typealias EncoderFactory = (
        VideoCodec,
        Int,
        Int,
        Int,
        @escaping (VideoEncoder.Output) -> Void
    ) -> (encoder: FrameEncoder?, status: OSStatus)
    typealias DisplayProvider = (CGDirectDisplayID) -> DisplayGeometry?
    typealias CaptureFactory = (
        _ onFrame: @escaping (CVPixelBuffer) -> Void,
        _ onStop: @escaping (String) -> Void
    ) -> DisplayCapture

    static let minForcedKeyFrameGapNanos: UInt64 = 250_000_000
    static let maxCaptureRestarts = 3
    /// How long a stopped or failed stream waits before it starts again. Tests shorten it.
    var captureRestartDelay: DispatchTimeInterval = .seconds(2)
    /// How long capture waits for the client's first `configure` before it starts on the main
    /// display with the default request. A viewer sends it right after `hello`, so the stream
    /// starts directly in the mode and codec it asks for.
    static let firstConfigureWait: DispatchTimeInterval = .milliseconds(250)
    /// Runtime encode failures in a row after which video counts as failed for good.
    static let maxConsecutiveEncodeFailures = 5

    let queue: DispatchQueue
    /// Names this pipeline's session to the virtual display controller.
    let owner: Int
    weak var sink: VideoSink?
    private let encoderFactory: EncoderFactory
    private let displayProvider: DisplayProvider
    private let virtualDisplays: VirtualDisplays
    private let captureFactory: CaptureFactory

    // Guarded by `queue`.
    private(set) var epoch: UInt64 = 0
    private(set) var activeCodec: VideoCodec = .h264
    private var request = StreamRequest.default
    private var display: DisplayGeometry?
    /// The display in place: the main one, or the virtual one at its size.
    private var displayApplied: DisplayTarget = .main
    private var displayID: CGDirectDisplayID = CGMainDisplayID()
    /// A display change is running on the virtual display controller.
    private var displayBusy = false
    /// Whether epoch-bound input may reach the Mac: false from the start of a display change
    /// until `applyConfiguration` sends the `config` of the display in place.
    private(set) var acceptsInput = true
    /// Bumped by each display change, each capture start and `stop`, so a capture restart
    /// scheduled before any of them does not start a second stream or one on a display that
    /// is going away.
    private var restartGeneration = 0
    private var encodedWidth = 0
    private var encodedHeight = 0
    private var active = false
    private var captureAllowed = false
    private var encoder: FrameEncoder?
    private var capture: DisplayCapture?
    private var captureGeneration = 0
    private(set) var captureRunning = false
    private var captureRestarts = 0
    /// The size and rate the running stream was last set to.
    private var captureApplied: (width: Int, height: Int, fps: Int)?
    private var captureUpdating = false
    /// The newest complete frame, re-encoded on a keyframe request when the screen is idle.
    private var latest: CVPixelBuffer?
    private var frameGuard = FrameGuard<CVPixelBuffer>()
    private var metrics = StreamMetrics()
    private var statsTimer: DispatchSourceTimer?
    private var lastPTS = CMTime.invalid
    private var forceKeyFrame = false
    /// Whether the single frame currently in flight requested a forced keyframe.
    private var inFlightForcedKeyFrame = false
    private var awaitingKeyFrame = true
    private var lastForcedKeyFrame: UInt64?
    private var keyFrameDeferred = false
    private var encodeFailures = 0
    /// The encoder was rebuilt in place after a failure, and has not produced a frame since.
    private var encoderRebuilt = false
    /// `start` ran and waits for the first `configure` (or `firstConfigureWait`).
    private var awaitingConfigure = false
    /// A `configure` arrived since `start`.
    private var configured = false
    /// `pause` stopped capture and encoding until `resume`; the display stays in place.
    private(set) var paused = false
    /// Whether epoch-bound input may reach the Mac now: never while paused, since nobody
    /// watches what it would do.
    var admitsInput: Bool { acceptsInput && !paused }

    init(
        queue: DispatchQueue,
        owner: Int,
        encoderFactory: @escaping EncoderFactory = VideoPipeline.defaultEncoderFactory,
        displayProvider: @escaping DisplayProvider = { DisplayGeometry.of($0) ?? DisplayGeometry.main() },
        virtualDisplays: VirtualDisplays = VirtualDisplayController.shared,
        captureFactory: @escaping CaptureFactory = { ScreenCapture(onFrame: $0, onStop: $1) }
    ) {
        self.queue = queue
        self.owner = owner
        self.encoderFactory = encoderFactory
        self.displayProvider = displayProvider
        self.virtualDisplays = virtualDisplays
        self.captureFactory = captureFactory
    }

    static func defaultEncoderFactory(
        codec: VideoCodec,
        width: Int,
        height: Int,
        fps: Int,
        output: @escaping (VideoEncoder.Output) -> Void
    ) -> (encoder: FrameEncoder?, status: OSStatus) {
        let next = VideoEncoder(width: width, height: height, fps: fps, codec: codec, output: output)
        let status = next.open()
        return status == noErr ? (next, noErr) : (nil, status)
    }

    /// Sends the first `config` and starts capture when it is allowed. Without capture the
    /// `config` still gives the geometry and epoch that input needs. Starts once a virtual
    /// display that an ended session is releasing is gone, so it never captures that one.
    ///
    /// Capture waits for the client's first `configure`, at most `firstConfigureWait`, so no
    /// epoch is encoded for a display or codec the client is about to replace.
    func start(captureAllowed: Bool) {
        guard !active else { return }
        active = true
        configured = false
        self.captureAllowed = captureAllowed
        if captureAllowed {
            startStatsTimer()
        }
        let generation = restartGeneration
        virtualDisplays.whenIdle { [weak self] in
            guard let self else { return }
            self.queue.async {
                guard self.active, generation == self.restartGeneration else { return }
                if self.configured || !captureAllowed {
                    self.begin()
                    return
                }
                self.awaitingConfigure = true
                self.queue.asyncAfter(deadline: .now() + Self.firstConfigureWait) { [weak self] in
                    guard let self, self.active, self.awaitingConfigure, generation == self.restartGeneration
                    else { return }
                    connLog("no configure within \(Self.firstConfigureWait); starting on the main display")
                    self.begin()
                }
            }
        }
    }

    /// The first epoch, on the display the request names: the main display at once, or the
    /// virtual display once it is in place, with no epoch on the main display before it.
    private func begin() {
        awaitingConfigure = false
        displayID = CGMainDisplayID()
        let target = captureAllowed ? request.target : .main
        guard target != .main, let main = displayProvider(displayID) else {
            applyConfiguration()
            if captureAllowed { startCapture() }
            return
        }
        // `advanceDisplay` needs the display in place; its `config` follows on the new one.
        display = main
        advanceDisplay()
    }

    /// Applies a `configure`: once its display is in place, a new epoch, encoder and `config`,
    /// then an `avcC` and an IDR.
    func reconfigure(_ configure: ConfigureRequest) {
        guard active else { return }
        do {
            request = try request.applying(configure)
        } catch {
            connLog("configure refused: \(error)")
            sink?.pipelineSend(.error(code: "configure_refused", message: String(describing: error)))
            return
        }
        configured = true
        // `resume` applies the newest request.
        guard !paused else { return }
        if awaitingConfigure {
            begin()
            return
        }
        guard display != nil || displayBusy else { return } // `start` applies it.
        if request.target == displayApplied {
            settle()
        } else {
            advanceDisplay()
        }
    }

    /// Asks for an IDR, at most one each 250 ms; a request inside that gap runs at its end.
    func requestKeyframe() {
        guard active, captureAllowed, !paused else { return }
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
        if let latest, let frame = frameGuard.enqueueIfIdle(latest) {
            encodeNow(frame)
        }
    }

    /// Stops capture, drops the encoder and releases the virtual display, so an idle helper
    /// uses no CPU and the Mac has its own main display back.
    func stop() {
        guard active else { return }
        active = false
        paused = false
        awaitingConfigure = false
        restartGeneration += 1
        stopStatsTimer()
        stopCapture()
        frameGuard.reset()
        inFlightForcedKeyFrame = false
        encoder?.invalidate()
        encoder = nil
        latest = nil
        // Queued at once, so a session that starts next waits for it (`start`).
        virtualDisplays.release(owner: owner, completion: nil)
    }

    /// Stops capture and encoding and keeps the display in place. A display change already
    /// running finishes, and `resume` goes on from the display it leaves.
    func pause() {
        guard active, !paused else { return }
        paused = true
        awaitingConfigure = false
        // No capture restart or first epoch scheduled before the pause may start.
        restartGeneration += 1
        stopStatsTimer()
        stopCapture()
        frameGuard.reset()
        inFlightForcedKeyFrame = false
        keyFrameDeferred = false
        encoder?.invalidate()
        encoder = nil
        latest = nil
        connLog("paused; display \(displayID) stays in place")
    }

    /// Restarts video: on another display or size if a `configure` during the pause asked for
    /// one, else on the display in place, with a new epoch, encoder and stream either way.
    func resume() {
        guard active, paused else { return }
        paused = false
        connLog("resumed")
        if captureAllowed { startStatsTimer() }
        // A display change that ran into the pause goes on when it ends (`displayChanged`).
        guard !displayBusy else { return }
        guard display != nil else {
            // Paused before the first epoch: begin as `start` would, with the newest request.
            let generation = restartGeneration
            virtualDisplays.whenIdle { [weak self] in
                guard let self else { return }
                self.queue.async {
                    guard self.active, !self.paused, generation == self.restartGeneration,
                          self.display == nil, !self.displayBusy
                    else { return }
                    self.begin()
                }
            }
            return
        }
        if (captureAllowed ? request.target : .main) != displayApplied {
            advanceDisplay()
        } else {
            settle()
        }
    }

    /// Ends the running stream; its late frames and errors are ignored.
    private func stopCapture() {
        captureGeneration += 1
        captureRunning = false
        captureUpdating = false
        captureApplied = nil
        if let capture {
            Task { await capture.stop() }
        }
        capture = nil
    }

    // MARK: Display

    /// Moves to the requested display, one change at a time. When the change ends, a newer
    /// request runs next; otherwise the stream settles on the display now in place.
    private func advanceDisplay() {
        guard active, !paused, !displayBusy, display != nil else { return }
        let target = captureAllowed ? request.target : .main
        guard target != displayApplied else { return }
        displayBusy = true
        restartGeneration += 1
        // The old display's pixels must never be re-encoded under the new display's epoch,
        // even when both have the same encoded size.
        latest = nil
        frameGuard.reset()
        inFlightForcedKeyFrame = false
        // Input aimed at the old layout must not land on the new one: release what is held
        // and refuse more until the new `config` is out.
        acceptsInput = false
        sink?.pipelineDisplayWillChange()
        // Another display needs another stream. A resize of the virtual display keeps its id,
        // and the running stream follows it with a configuration update.
        if target.mode != displayApplied.mode { stopCapture() }
        let started = DispatchTime.now().uptimeNanoseconds
        switch target {
        case let .virtual(width, height):
            virtualDisplays.acquire(owner: owner, width: width, height: height) { [weak self] result in
                guard let self else { return }
                self.queue.async {
                    self.displayChanged(to: target, result: result.map(\.displayID), started: started)
                }
            }
        case .main:
            virtualDisplays.release(owner: owner) { [weak self] in
                guard let self else { return }
                self.queue.async {
                    self.displayChanged(to: .main, result: .success(CGMainDisplayID()), started: started)
                }
            }
        }
    }

    private func displayChanged(
        to target: DisplayTarget,
        result: Result<CGDirectDisplayID, VirtualDisplayController.Failure>,
        started: UInt64
    ) {
        displayBusy = false
        guard active else { return }
        switch result {
        case let .success(id):
            displayApplied = target
            displayID = id
            // Frames that arrived during the change may still show the old display.
            latest = nil
            let millis = (DispatchTime.now().uptimeNanoseconds &- started) / 1_000_000
            connLog("display \(id) in place for \(target.mode.rawValue) in \(millis) ms")
        case let .failure(failure):
            // The controller removed the virtual display: a failed resize may have left it at
            // 1x or between sizes. Whatever was in place, the main display is now, and the
            // stream on the virtual display ends. Asking again for this size would fail the
            // same way; a newer request that came during the change (such as Fit, or the size
            // before it) still runs next, on a fresh display verified at 2x.
            if displayApplied.mode == .dynamic {
                stopCapture()
                displayApplied = .main
                displayID = CGMainDisplayID()
            }
            if request.target == target { request.target = .main }
            sink?.pipelineSend(.error(code: "virtual_display_failed", message: failure.description))
        }
        // `resume` goes on from the display now in place.
        guard !paused else { return }
        if (captureAllowed ? request.target : .main) != displayApplied {
            advanceDisplay()
        } else {
            settle()
        }
    }

    /// A new epoch on the display in place, and a stream that matches it.
    private func settle() {
        guard active, !paused, !displayBusy else { return }
        applyConfiguration()
        // A failed encoder may have started the move back to the main display.
        guard captureAllowed, !displayBusy else { return }
        if capture == nil {
            startCapture()
        } else {
            pushCaptureConfiguration()
        }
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
            scale: display.scale,
            mode: displayApplied.mode,
            codec: activeCodec
        )
    }

    /// A new epoch and encoder at the requested size. A dynamic display that the open encoder
    /// cannot take at 2x within the request's bounds is resized first, with no `config` for it.
    private func applyConfiguration() {
        guard let display = displayProvider(displayID) else {
            sink?.pipelineSend(.error(code: "no_display", message: "no display to capture"))
            // With no stream running nothing would try again: end the session, so it does not
            // hold the display awake for a viewer that sees nothing. Not `videoFailed`: it would
            // move to the main display, which is the one missing.
            if captureAllowed, capture == nil {
                connLog("video failed: no display to capture; closing the connection")
                sink?.pipelineFailed("no display to capture")
            }
            return
        }
        self.display = display
        displayID = display.id
        epoch += 1
        let epochNow = epoch

        frameGuard.reset()
        inFlightForcedKeyFrame = false
        encoder?.invalidate()
        encoder = nil
        activeCodec = .h264
        // Each codec has its own pixel cap, so each candidate gets its own size.
        var size = request.encodedSize(for: display, codec: .h264)
        var encoderFailed = false
        if captureAllowed {
            var lastStatus: OSStatus = noErr
            for candidate in request.codecCandidates {
                size = request.encodedSize(for: display, codec: candidate)
                let (next, status) = encoderFactory(candidate, size.width, size.height, request.fps) { [weak self] output in
                    guard let self else { return }
                    self.queue.async { self.encoded(output, epoch: epochNow) }
                }
                if status == noErr, let next {
                    if candidate == .hevc && !next.usingHardwareAcceleration {
                        connLog("HEVC encoder is software-only; falling back to H.264")
                        next.invalidate()
                        continue
                    }
                    encoder = next
                    activeCodec = next.codec
                    lastPTS = .invalid
                    encodeFailures = 0
                    break
                }
                lastStatus = status
                if candidate == .hevc {
                    connLog("could not create the HEVC encoder (OSStatus \(status)); falling back to H.264")
                }
            }
            if encoder == nil {
                connLog("could not create the H.264 encoder (OSStatus \(lastStatus))")
                sink?.pipelineSend(.error(code: "encoder_failed", message: "could not create the H.264 encoder (OSStatus \(lastStatus))"))
                encoderFailed = true
            }
        }
        if let encoder, fitVirtualDisplay(for: activeCodec) {
            // Not this display's epoch: the smaller display's `config` comes when it is in place.
            encoder.invalidate()
            self.encoder = nil
            return
        }
        if size.width != encodedWidth || size.height != encodedHeight {
            latest = nil
        }
        encodedWidth = size.width
        encodedHeight = size.height
        forceKeyFrame = true
        awaitingKeyFrame = true
        if let config = currentConfig {
            let hw = encoder.map { " hw=\($0.usingHardwareAcceleration)" } ?? ""
            connLog("epoch \(epochNow): \(displayApplied.mode.rawValue) display \(display.id) "
                + "\(display.logicalWidth)x\(display.logicalHeight) pt, encoded \(encodedWidth)x\(encodedHeight) "
                + "at \(request.fps) fps codec=\(activeCodec.rawValue)\(hw)")
            sink?.pipelineSend(.config(config))
            // Input for this epoch maps to this display; during a change it waits for the next.
            acceptsInput = !displayBusy
        }
        if let latest, let frame = frameGuard.enqueueIfIdle(latest) {
            encodeNow(frame)
        }
        if encoderFailed { videoFailed("no encoder could be created") }
    }

    /// Moves off a virtual display that `codec` cannot encode at exact 2x within the request's
    /// bounds (HEVC failed and H.264 took over, or the bounds shrank): to the largest display
    /// that fits, or to the main display when none of the served sizes does. Capture so never
    /// resamples a dynamic display. True when that change started.
    private func fitVirtualDisplay(for codec: VideoCodec) -> Bool {
        guard case let .virtual(width, height) = displayApplied, request.target == displayApplied else { return false }
        let fitted = StreamRequest.dynamicSize(
            width: width, height: height, codec: codec, maxWidth: request.maxWidth, maxHeight: request.maxHeight
        )
        if let fitted, fitted == (width, height) { return false }
        if let fitted {
            connLog("\(codec.rawValue) within \(request.maxWidth)x\(request.maxHeight) px cannot take "
                + "\(width)x\(height) pt at 2x; resizing the virtual display to \(fitted.width)x\(fitted.height) pt")
            request.target = .virtual(width: fitted.width, height: fitted.height)
        } else {
            let refusal = ConfigureRefusal.noDynamicSize(
                width: width, height: height, maxWidth: request.maxWidth, maxHeight: request.maxHeight
            )
            connLog("\(refusal); releasing the virtual display")
            sink?.pipelineSend(.error(code: "configure_refused", message: refusal.description))
            request.target = .main
        }
        // The display is in place and video is allowed, so the change always starts. A resize
        // that fails ends on the main display (`displayChanged`).
        advanceDisplay()
        return true
    }

    /// Video failed for good: move back to the main display rather than leave the Mac's
    /// desktop on a virtual display with no video. A later `configure` may ask for it again.
    /// False when the main display is already the one in place.
    @discardableResult
    private func releaseVirtualDisplayAfterFailure() -> Bool {
        guard request.target != .main || displayApplied != .main else { return false }
        connLog("video failed on the virtual display; releasing it")
        request.target = .main
        // During a change, `displayChanged` moves on to the main display when it ends.
        advanceDisplay()
        return true
    }

    /// The encoder failed for good. On a virtual display the main display gets a fresh
    /// encoder when it is back in place. On the main display the encoder is rebuilt in place
    /// once; failing again before it produced a frame ends the session.
    private func encoderFailedForGood(_ detail: String) {
        if releaseVirtualDisplayAfterFailure() { return }
        guard !encoderRebuilt else {
            videoFailed("the encoder failed again after its rebuild: \(detail)")
            return
        }
        encoderRebuilt = true
        connLog("encoder failed (\(detail)); rebuilding it on the main display")
        settle()
    }

    /// Video cannot recover on the main display: the session closes so the viewer reconnects.
    private func videoFailed(_ reason: String) {
        if releaseVirtualDisplayAfterFailure() { return }
        connLog("video failed: \(reason); closing the connection")
        sink?.pipelineFailed(reason)
    }

    // MARK: Capture

    private func startCapture() {
        guard active, !paused, let display else { return }
        captureGeneration += 1
        // A restart timer of an earlier stream must not replace this one.
        restartGeneration += 1
        captureUpdating = false
        captureApplied = nil
        let generation = captureGeneration
        let capture = captureFactory(
            { [weak self] pixelBuffer in
                self?.captured(pixelBuffer, generation: generation)
            },
            { [weak self] reason in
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
                    self.captureApplied = started
                    connLog("capture started")
                    self.pushCaptureConfiguration()
                }
            } catch {
                let message = String(describing: error)
                queue.async { [weak self] in
                    guard let self, self.active, generation == self.captureGeneration else { return }
                    connLog("capture failed: \(message)")
                    self.sink?.pipelineSend(.error(code: "capture_failed", message: message))
                    self.captureEnded("capture could not start: \(message)")
                }
            }
        }
    }

    /// Sets the stream to the encoder's size and rate, one update at a time. Called again when
    /// an update ends, so the newest configuration wins.
    private func pushCaptureConfiguration() {
        guard active, captureRunning, !captureUpdating, let capture else { return }
        let target = (width: encodedWidth, height: encodedHeight, fps: request.fps)
        if let applied = captureApplied, applied == target { return }
        captureUpdating = true
        let configuration = ScreenCapture.configuration(width: target.width, height: target.height, fps: target.fps)
        let generation = captureGeneration
        let queue = self.queue
        Task { [weak self] in
            var failure: String?
            do {
                try await capture.update(configuration)
            } catch {
                failure = String(describing: error)
            }
            queue.async { [weak self] in
                guard let self, self.active, generation == self.captureGeneration else { return }
                self.captureUpdating = false
                if let failure {
                    // The stream keeps its old size, which ScreenCaptureKit would resample the
                    // display to. Start a fresh stream at the encoder's size instead (the newest,
                    // if a `configure` came during the update); if that fails, video fails.
                    connLog("capture reconfiguration failed: \(failure); restarting capture")
                    self.sink?.pipelineSend(.error(code: "capture_failed", message: failure))
                    self.stopCapture()
                    if !self.displayBusy { self.startCapture() }
                    return
                }
                self.captureApplied = target
                self.pushCaptureConfiguration()
            }
        }
    }

    private func captureStopped(_ reason: String, generation: Int) {
        guard active, generation == captureGeneration else { return }
        captureRunning = false
        capture = nil
        connLog("capture stopped: \(reason)")
        sink?.pipelineSend(.error(code: "capture_stopped", message: reason))
        captureEnded("capture stopped: \(reason)")
    }

    /// The stream stopped or could not start: start a fresh one after `captureRestartDelay`,
    /// up to `maxCaptureRestarts` times. Then the session closes, on the main display and on a
    /// virtual one alike, so the viewer reconnects instead of watching a frozen picture.
    private func captureEnded(_ reason: String) {
        captureRunning = false
        capture = nil
        guard captureRestarts < Self.maxCaptureRestarts else {
            connLog("video failed: \(reason), after \(captureRestarts) restarts; closing the connection")
            sink?.pipelineFailed("\(reason), after \(captureRestarts) restarts")
            return
        }
        captureRestarts += 1
        let scheduled = restartGeneration
        queue.asyncAfter(deadline: .now() + captureRestartDelay) { [weak self] in
            // A display change or stop since then owns the next start: `settle` starts capture
            // once the display is in place.
            guard let self, self.active, !self.displayBusy, self.capture == nil,
                  self.restartGeneration == scheduled
            else { return }
            self.startCapture()
        }
    }

    /// A complete frame from the stream, on `queue`.
    private func captured(_ pixelBuffer: CVPixelBuffer, generation: Int) {
        // During a display change the display passes through other modes (a resize starts at
        // 1x): none of its frames are encoded until the change is verified.
        guard active, !paused, generation == captureGeneration, !displayBusy else { return }
        // Frames of the previous size still arrive until the stream applies a new size.
        guard CVPixelBufferGetWidth(pixelBuffer) == encodedWidth,
              CVPixelBufferGetHeight(pixelBuffer) == encodedHeight
        else {
            return
        }
        latest = pixelBuffer
        switch frameGuard.submit(pixelBuffer) {
        case let .encodeNow(frame):
            encodeNow(frame)
        case let .queued(droppedPrevious):
            if droppedPrevious {
                metrics.recordGuardDrop()
            }
        }
    }

    // MARK: Encoding

    /// Encodes a frame, as an IDR when one is due. Timestamps come from the host clock and
    /// always increase, so a re-encoded frame gets a fresh one.
    private func encodeNow(_ pixelBuffer: CVPixelBuffer) {
        guard let encoder else {
            inFlightForcedKeyFrame = false
            frameGuard.cancelInFlight()
            return
        }
        var pts = CMClockGetTime(CMClockGetHostTimeClock())
        if lastPTS.isValid && CMTimeCompare(pts, lastPTS) <= 0 {
            pts = CMTimeAdd(lastPTS, CMTime(value: 1, timescale: 1000))
        }
        lastPTS = pts
        let force = forceKeyFrame
        inFlightForcedKeyFrame = force
        let status = encoder.encode(pixelBuffer, pts: pts, forceKeyFrame: force)
        if status == noErr {
            if force { forceKeyFrame = false }
        } else {
            inFlightForcedKeyFrame = false
            frameGuard.cancelInFlight()
            noteEncodeFailure(status)
        }
    }

    private func encoded(_ output: VideoEncoder.Output, epoch frameEpoch: UInt64) {
        // The encoder a pause dropped may still deliver: none of its frames go out.
        guard active, !paused, frameEpoch == epoch else { return }
        let wasForcedKeyFrame = inFlightForcedKeyFrame
        inFlightForcedKeyFrame = false
        var retryStaticKeyFrame = false
        defer {
            if active, frameEpoch == epoch, !displayBusy {
                if let next = frameGuard.finish() {
                    encodeNow(next)
                } else if retryStaticKeyFrame {
                    requestKeyframe()
                }
            }
        }
        switch output {
        case let .failed(status):
            noteEncodeFailure(status)
            forceKeyFrame = true
        case .dropped:
            if awaitingKeyFrame || wasForcedKeyFrame {
                forceKeyFrame = true
                retryStaticKeyFrame = true
            }
        case let .frame(frame):
            let payloadBytes = max(0, frame.frame.count - ScreenProtocol.lengthPrefixBytes - 1)
            if frame.isKeyFrame {
                guard let format = frame.format,
                      let record = DecoderConfig.record(for: activeCodec, from: format)
                else {
                    noteEncodeFailure(nil)
                    forceKeyFrame = true
                    return
                }
                // Every keyframe carries its decoder config record (avcC or hvcC) first: a client
                // or relay that dropped the last one can always decode a recovery keyframe.
                guard let configFrame = Framing.frame(.avcConfig, payload: record) else { return }
                sink?.pipelineSend(.avcConfig, frame: configFrame)
                awaitingKeyFrame = false
                encodeFailures = 0
                encoderRebuilt = false
                metrics.recordFrame(payloadBytes: payloadBytes, encodeNanos: frame.encodeNanos, isKeyFrame: true)
                sink?.pipelineSend(.keyFrame, frame: frame.frame)
            } else {
                if awaitingKeyFrame || wasForcedKeyFrame {
                    forceKeyFrame = true
                    retryStaticKeyFrame = true
                }
                guard !awaitingKeyFrame else {
                    return
                }
                encodeFailures = 0
                encoderRebuilt = false
                metrics.recordFrame(payloadBytes: payloadBytes, encodeNanos: frame.encodeNanos, isKeyFrame: false)
                sink?.pipelineSend(.deltaFrame, frame: frame.frame)
            }
        }
    }

    // MARK: Testing

    /// Configures an active single-epoch pipeline with an injected encoder for unit tests.
    func startForTesting(
        encoder: FrameEncoder,
        width: Int,
        height: Int,
        forceKeyFrame: Bool = true,
        awaitingKeyFrame: Bool = true
    ) {
        active = true
        captureAllowed = true
        encodedWidth = width
        encodedHeight = height
        epoch = 1
        self.encoder = encoder
        self.activeCodec = encoder.codec
        self.forceKeyFrame = forceKeyFrame
        self.awaitingKeyFrame = awaitingKeyFrame
        frameGuard.reset()
        inFlightForcedKeyFrame = false
    }

    func applyConfigurationForTesting() {
        active = true
        captureAllowed = true
        applyConfiguration()
    }

    func deliverCapturedForTesting(_ pixelBuffer: CVPixelBuffer) {
        captured(pixelBuffer, generation: captureGeneration)
    }

    func deliverEncodedForTesting(_ output: VideoEncoder.Output, epoch frameEpoch: UInt64 = 1) {
        encoded(output, epoch: frameEpoch)
    }

    /// Whether the per-second stats timer runs.
    var statsTimerRunningForTesting: Bool { statsTimer != nil }

    /// Leaves the running capture no restarts, so its next stop is its last.
    func exhaustCaptureRestartsForTesting() {
        captureRestarts = Self.maxCaptureRestarts
    }

    private func startStatsTimer() {
        stopStatsTimer()
        metrics = StreamMetrics()
        let timer = DispatchSource.makeTimerSource(queue: queue)
        timer.schedule(deadline: .now() + .seconds(1), repeating: .seconds(1))
        timer.setEventHandler { [weak self] in
            guard let self, self.active, let encoder = self.encoder else { return }
            let now = DispatchTime.now().uptimeNanoseconds
            if let summary = self.metrics.flushSummary(
                nowNanos: now,
                hardwareEncoder: encoder.usingHardwareAcceleration,
                codec: encoder.codec
            ) {
                connLog(summary)
            }
        }
        timer.resume()
        statsTimer = timer
    }

    private func stopStatsTimer() {
        statsTimer?.cancel()
        statsTimer = nil
    }

    /// Logs and reports the first few failures in a row, not every frame's. Failures that go
    /// on, or a session VideoToolbox has invalidated, end video on the virtual display (the
    /// main display then gets a fresh encoder) or rebuild the main display's encoder once.
    private func noteEncodeFailure(_ status: OSStatus?) {
        encodeFailures += 1
        if encodeFailures <= 3 {
            let detail = status.map { "OSStatus \($0)" } ?? "no parameter sets in the keyframe's format"
            connLog("encoding failed: \(detail)")
            sink?.pipelineSend(.error(code: "encode_failed", message: "encoding failed: \(detail)"))
        }
        if encodeFailures >= Self.maxConsecutiveEncodeFailures || status == OSStatus(kVTInvalidSessionErr) {
            encodeFailures = 0
            encoderFailedForGood(status.map { "OSStatus \($0)" } ?? "no parameter sets")
        }
    }
}
