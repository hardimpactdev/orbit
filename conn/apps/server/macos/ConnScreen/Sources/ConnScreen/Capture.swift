import CoreGraphics
import CoreMedia
import CoreVideo
import Foundation
import ScreenCaptureKit

/// The main display's geometry.
struct MainDisplay {
    let id: CGDirectDisplayID
    /// Size in points.
    let logicalWidth: Int
    let logicalHeight: Int
    /// Size in pixels.
    let pixelWidth: Int
    let pixelHeight: Int

    var scale: Float {
        logicalWidth > 0 ? Float(pixelWidth) / Float(logicalWidth) : 1
    }

    static func current() -> MainDisplay? {
        let id = CGMainDisplayID()
        let bounds = CGDisplayBounds(id)
        let logicalWidth = Int(bounds.width.rounded())
        let logicalHeight = Int(bounds.height.rounded())
        guard logicalWidth > 0, logicalHeight > 0 else { return nil }
        var pixelWidth = CGDisplayPixelsWide(id)
        var pixelHeight = CGDisplayPixelsHigh(id)
        if let mode = CGDisplayCopyDisplayMode(id), mode.pixelWidth > 0, mode.pixelHeight > 0 {
            pixelWidth = mode.pixelWidth
            pixelHeight = mode.pixelHeight
        }
        if pixelWidth <= 0 || pixelHeight <= 0 {
            pixelWidth = logicalWidth
            pixelHeight = logicalHeight
        }
        return MainDisplay(
            id: id,
            logicalWidth: logicalWidth,
            logicalHeight: logicalHeight,
            pixelWidth: pixelWidth,
            pixelHeight: pixelHeight
        )
    }

    var info: DisplayInfo {
        DisplayInfo(
            displayID: id,
            logicalWidth: UInt32(clamping: logicalWidth),
            logicalHeight: UInt32(clamping: logicalHeight),
            pixelWidth: UInt32(clamping: pixelWidth),
            pixelHeight: UInt32(clamping: pixelHeight),
            scale: scale
        )
    }
}

/// The requested stream bounds and rate, clamped to what the helper serves.
struct StreamRequest: Equatable {
    static let widthRange = 320...2880
    static let heightRange = 200...1800
    static let fpsRange = 1...60
    static let `default` = StreamRequest(maxWidth: 1440, maxHeight: 900, fps: 30)

    var maxWidth: Int
    var maxHeight: Int
    var fps: Int

    /// Applies a `configure`: absent fields keep their value, present ones are clamped.
    func applying(maxWidth newWidth: UInt32?, maxHeight newHeight: UInt32?, fps newFPS: UInt32?) -> StreamRequest {
        var next = self
        if let newWidth { next.maxWidth = Self.clamp(newWidth, to: Self.widthRange) }
        if let newHeight { next.maxHeight = Self.clamp(newHeight, to: Self.heightRange) }
        if let newFPS { next.fps = Self.clamp(newFPS, to: Self.fpsRange) }
        return next
    }

    private static func clamp(_ value: UInt32, to range: ClosedRange<Int>) -> Int {
        min(max(Int(value), range.lowerBound), range.upperBound)
    }

    /// The encoded size: the display's aspect ratio inside the request, never above the
    /// display's pixel size, in even numbers.
    func encodedSize(for display: MainDisplay) -> (width: Int, height: Int) {
        let aspect = Double(display.logicalWidth) / Double(display.logicalHeight)
        let boundW = Double(min(maxWidth, max(display.pixelWidth, 2)))
        let boundH = Double(min(maxHeight, max(display.pixelHeight, 2)))
        var width = boundW
        var height = width / aspect
        if height > boundH {
            height = boundH
            width = height * aspect
        }
        func even(_ value: Double) -> Int { max(2, Int((value / 2).rounded(.down)) * 2) }
        return (even(width), even(height))
    }
}

/// An SCStream of the main display. Frames arrive on the queue given to `start`.
final class ScreenCapture: NSObject, SCStreamOutput, SCStreamDelegate, @unchecked Sendable {
    private let onFrame: (CVPixelBuffer) -> Void
    private let onStop: (String) -> Void
    private let lock = NSLock()
    // Guarded by `lock`.
    private var activeStream: SCStream?
    private var stopRequested = false

    /// `onFrame` gets each complete frame on the sample queue. `onStop` runs on an arbitrary
    /// thread when the stream stops with an error.
    init(onFrame: @escaping (CVPixelBuffer) -> Void, onStop: @escaping (String) -> Void) {
        self.onFrame = onFrame
        self.onStop = onStop
    }

    static func configuration(width: Int, height: Int, fps: Int) -> SCStreamConfiguration {
        let config = SCStreamConfiguration()
        config.width = width
        config.height = height
        config.minimumFrameInterval = CMTime(value: 1, timescale: CMTimeScale(fps))
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
        config.showsCursor = true
        config.queueDepth = 5
        return config
    }

    /// Starts capturing the display `displayID`. Throws `CaptureError.stopped` when `stop`
    /// ran while the stream was starting; the stream is stopped again then.
    func start(displayID: CGDirectDisplayID, configuration: SCStreamConfiguration, queue: DispatchQueue) async throws {
        let content = try await SCShareableContent.current
        guard let display = content.displays.first(where: { $0.displayID == displayID }) else {
            throw CaptureError.displayNotFound
        }
        let filter = SCContentFilter(display: display, excludingWindows: [])
        let stream = SCStream(filter: filter, configuration: configuration, delegate: self)
        try stream.addStreamOutput(self, type: .screen, sampleHandlerQueue: queue)
        let stoppedEarly = locked { () -> Bool in
            if !stopRequested { activeStream = stream }
            return stopRequested
        }
        if stoppedEarly { throw CaptureError.stopped }
        try await stream.startCapture()
        if locked({ stopRequested }) {
            try? await stream.stopCapture()
            throw CaptureError.stopped
        }
    }

    func update(_ configuration: SCStreamConfiguration) async throws {
        guard let stream = locked({ activeStream }) else { return }
        try await stream.updateConfiguration(configuration)
    }

    /// Stops the stream, also one that is still starting. Final: the object is not restarted.
    func stop() async {
        let stream = locked { () -> SCStream? in
            stopRequested = true
            defer { activeStream = nil }
            return activeStream
        }
        guard let stream else { return }
        do {
            try await stream.stopCapture()
        } catch {
            connLog("stopping capture: \(error.localizedDescription)")
        }
    }

    /// Runs `body` under `lock`. Synchronous, so async callers never hold the lock across a
    /// suspension.
    private func locked<T>(_ body: () -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return body()
    }

    // MARK: SCStreamOutput

    func stream(_ stream: SCStream, didOutputSampleBuffer sampleBuffer: CMSampleBuffer, of type: SCStreamOutputType) {
        guard type == .screen, sampleBuffer.isValid,
              let attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, createIfNecessary: false)
              as? [[SCStreamFrameInfo: Any]],
              let first = attachments.first,
              let rawStatus = first[SCStreamFrameInfo.status] as? Int,
              let status = SCFrameStatus(rawValue: rawStatus),
              status == .complete,
              let pixelBuffer = CMSampleBufferGetImageBuffer(sampleBuffer)
        else {
            return
        }
        onFrame(pixelBuffer)
    }

    // MARK: SCStreamDelegate

    func stream(_ stream: SCStream, didStopWithError error: Error) {
        onStop(error.localizedDescription)
    }
}

enum CaptureError: Error, CustomStringConvertible {
    case displayNotFound
    case stopped

    var description: String {
        switch self {
        case .displayNotFound: return "the main display is not in the shareable content"
        case .stopped: return "capture was stopped while it started"
        }
    }
}
