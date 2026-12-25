import CoreGraphics
import CoreMedia
import CoreVideo
import Foundation
import ScreenCaptureKit

/// A display's geometry: the main display's, or the virtual display's in the dynamic mode.
struct DisplayGeometry {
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

    static func main() -> DisplayGeometry? {
        of(CGMainDisplayID())
    }

    static func of(_ id: CGDirectDisplayID) -> DisplayGeometry? {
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
        return DisplayGeometry(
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

/// Which display a request captures.
enum DisplayTarget: Equatable {
    /// The Mac's own main display.
    case main
    /// The virtual display at this size in points, at 2x.
    case virtual(width: Int, height: Int)

    var mode: DisplayMode {
        switch self {
        case .main: return .fixed
        case .virtual: return .dynamic
        }
    }
}

/// The requested display, stream bounds and rate, clamped to what the helper serves.
struct StreamRequest: Equatable {
    /// Up to the virtual display's largest 2x size.
    static let widthRange = 320...Int(VirtualDisplayController.maxPixelsWide)
    static let heightRange = 200...Int(VirtualDisplayController.maxPixelsHigh)
    static let fpsRange = 1...60

    /// The largest frame `codec` encodes: H.264 level 5.2's 36,864 macroblocks (9,437,184 px),
    /// or HEVC level 6.0's MaxLumaPs (35,651,584 px). A fixed display above it is encoded
    /// scaled down to fit, rather than not at all; a dynamic display is sized to fit instead
    /// (`dynamicSize`).
    static func maxEncodedPixels(for codec: VideoCodec) -> Int {
        switch codec {
        case .h264: return 36_864 * 256
        case .hevc: return 35_651_584
        }
    }

    /// The dynamic display for a view of `width` by `height` points: the largest size of the
    /// view's aspect ratio, in even points, whose 2x pixels fit `maxWidth` by `maxHeight` and
    /// `codec`'s level. Capture then streams it at exactly 2x, never resampled. Nil when that
    /// size is below the served range.
    static func dynamicSize(
        width: Int,
        height: Int,
        codec: VideoCodec,
        maxWidth: Int,
        maxHeight: Int
    ) -> (width: Int, height: Int)? {
        let maxPoints = maxEncodedPixels(for: codec) / 4
        func fits(_ w: Int, _ h: Int) -> Bool { 2 * w <= maxWidth && 2 * h <= maxHeight && w * h <= maxPoints }
        var fitted = (width: width, height: height)
        if !fits(width, height) {
            let shrink = min(
                Double(maxWidth) / Double(2 * width),
                Double(maxHeight) / Double(2 * height),
                (Double(maxPoints) / Double(width * height)).squareRoot()
            )
            fitted = (Int(Double(width) * shrink) & ~1, Int(Double(height) * shrink) & ~1)
            // Rounding can leave a side or the area a hair over its bound.
            while fitted.width > 0, fitted.height > 0, !fits(fitted.width, fitted.height) {
                if 2 * fitted.width > maxWidth {
                    fitted.width -= 2
                } else if 2 * fitted.height > maxHeight {
                    fitted.height -= 2
                } else if fitted.width >= fitted.height {
                    fitted.width -= 2
                } else {
                    fitted.height -= 2
                }
            }
        }
        guard fitted.width >= VirtualDisplayController.widthRange.lowerBound,
              fitted.height >= VirtualDisplayController.heightRange.lowerBound
        else { return nil }
        return fitted
    }

    /// The main display at its full pixel size (2x on a Retina display), 60 fps, H.264 until
    /// a client advertises HEVC.
    static let `default` = StreamRequest(
        maxWidth: widthRange.upperBound,
        maxHeight: heightRange.upperBound,
        fps: 60,
        target: .main,
        codecs: [.h264]
    )

    var maxWidth: Int
    var maxHeight: Int
    var fps: Int
    var target: DisplayTarget
    var codecs: [VideoCodec]

    /// Codec preference order to try when opening an encoder: HEVC first if the client
    /// advertised it, always falling back to H.264.
    var codecCandidates: [VideoCodec] {
        codecs.contains(.hevc) ? [.hevc, .h264] : [.h264]
    }

    var preferredCodec: VideoCodec {
        codecs.contains(.hevc) ? .hevc : .h264
    }

    /// Applies a `configure`: absent fields keep their value, present ones are clamped. A
    /// `dynamic` request without both view sides keeps the current target. A dynamic view is
    /// sized to its bounds and the preferred codec (`dynamicSize`); `VideoPipeline` shrinks it
    /// again if another encoder opens. Throws when no served display fits the bounds at 2x.
    func applying(_ configure: ConfigureRequest) throws -> StreamRequest {
        var next = self
        if let newWidth = configure.maxWidth { next.maxWidth = Self.clamp(newWidth, to: Self.widthRange) }
        if let newHeight = configure.maxHeight { next.maxHeight = Self.clamp(newHeight, to: Self.heightRange) }
        if let newFPS = configure.fps { next.fps = Self.clamp(newFPS, to: Self.fpsRange) }
        if let newCodecs = configure.codecs { next.codecs = newCodecs }
        switch configure.mode {
        case .fixed:
            next.target = .main
        case .dynamic:
            if let width = configure.logicalWidth, let height = configure.logicalHeight {
                let view = VirtualDisplayController.clamp(width: width, height: height)
                guard let size = Self.dynamicSize(
                    width: view.width,
                    height: view.height,
                    codec: next.preferredCodec,
                    maxWidth: next.maxWidth,
                    maxHeight: next.maxHeight
                ) else {
                    throw ConfigureRefusal.noDynamicSize(
                        width: view.width, height: view.height, maxWidth: next.maxWidth, maxHeight: next.maxHeight
                    )
                }
                next.target = .virtual(width: size.width, height: size.height)
            }
        case nil:
            break
        }
        return next
    }

    private static func clamp(_ value: UInt32, to range: ClosedRange<Int>) -> Int {
        min(max(Int(value), range.lowerBound), range.upperBound)
    }

    /// The encoded size: the display's aspect ratio inside the request, never above the
    /// display's pixel size nor `codec`'s `maxEncodedPixels`, in even numbers. A display that
    /// fits is encoded at exactly its pixel size.
    func encodedSize(for display: DisplayGeometry, codec: VideoCodec) -> (width: Int, height: Int) {
        let maxPixels = Self.maxEncodedPixels(for: codec)
        func even(_ value: Double) -> Int { max(2, Int((value / 2).rounded(.down)) * 2) }
        if display.pixelWidth <= maxWidth, display.pixelHeight <= maxHeight,
           display.pixelWidth * display.pixelHeight <= maxPixels {
            // No aspect-ratio arithmetic: its rounding could cost a row and resample the frame.
            return (even(Double(display.pixelWidth)), even(Double(display.pixelHeight)))
        }
        let aspect = Double(display.logicalWidth) / Double(display.logicalHeight)
        let boundW = Double(min(maxWidth, max(display.pixelWidth, 2)))
        let boundH = Double(min(maxHeight, max(display.pixelHeight, 2)))
        var width = boundW
        var height = width / aspect
        if height > boundH {
            height = boundH
            width = height * aspect
        }
        let area = width * height
        if area > Double(maxPixels) {
            let shrink = (Double(maxPixels) / area).squareRoot()
            width *= shrink
            height *= shrink
        }
        return (even(width), even(height))
    }
}

/// Why a `configure` was refused; the stream keeps its previous request.
enum ConfigureRefusal: Error, CustomStringConvertible {
    case noDynamicSize(width: Int, height: Int, maxWidth: Int, maxHeight: Int)

    var description: String {
        switch self {
        case let .noDynamicSize(width, height, maxWidth, maxHeight):
            return "no dynamic display of \(width)x\(height) pt fits \(maxWidth)x\(maxHeight) px at 2x"
        }
    }
}

/// What `VideoPipeline` needs from a display stream: ScreenCaptureKit's, or a test double.
protocol DisplayCapture: AnyObject, Sendable {
    func start(displayID: CGDirectDisplayID, configuration: SCStreamConfiguration, queue: DispatchQueue) async throws
    func update(_ configuration: SCStreamConfiguration) async throws
    func stop() async
}

/// An SCStream of one display. Frames arrive on the queue given to `start`.
final class ScreenCapture: NSObject, SCStreamOutput, SCStreamDelegate, DisplayCapture, @unchecked Sendable {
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

    /// Allow slightly early refreshes without admitting the intervening refresh on a 120 Hz
    /// display at 60 fps. ScreenCaptureKit alone limits the capture rate.
    static func captureInterval(fps: Int) -> CMTime {
        let requested = CMTime(value: 1, timescale: CMTimeScale(fps))
        let margin = CMTime(value: 4, timescale: 1_000)
        let halfInterval = CMTime(value: 1, timescale: CMTimeScale(2 * fps))
        return max(requested - margin, halfInterval)
    }

    /// Full-range 4:2:0 (`420f`) with BT.601 coefficients in sRGB: the encoder tags the stream
    /// the same way, and the client's decoder hands the planes to its renderer unconverted,
    /// which applies exactly this matrix.
    static func configuration(width: Int, height: Int, fps: Int) -> SCStreamConfiguration {
        let config = SCStreamConfiguration()
        config.width = width
        config.height = height
        config.minimumFrameInterval = captureInterval(fps: fps)
        config.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
        // The same string as `kCGDisplayStreamYCbCrMatrix_ITU_R_601_4`, without the deprecated
        // CGDisplayStream API.
        config.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_601_4
        config.colorSpaceName = CGColorSpace.sRGB
        config.scalesToFit = true
        // Hide the guest cursor in captured frames so only the viewer's local cursor is shown.
        config.showsCursor = false
        config.queueDepth = 5
        return config
    }

    /// Starts capturing the display `displayID`. Throws `CaptureError.stopped` when `stop`
    /// ran while the stream was starting; the stream is stopped again then.
    func start(displayID: CGDirectDisplayID, configuration: SCStreamConfiguration, queue: DispatchQueue) async throws {
        let display = try await Self.shareableDisplay(displayID)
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

    /// The display as ScreenCaptureKit lists it. A display that was just created can take a
    /// moment to be listed, so this asks again for up to a second.
    private static func shareableDisplay(_ displayID: CGDirectDisplayID) async throws -> SCDisplay {
        for attempt in 0..<20 {
            let content = try await SCShareableContent.current
            if let display = content.displays.first(where: { $0.displayID == displayID }) {
                return display
            }
            if attempt < 19 { try await Task.sleep(nanoseconds: 50_000_000) }
        }
        throw CaptureError.displayNotFound(displayID)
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
    case displayNotFound(CGDirectDisplayID)
    case stopped

    var description: String {
        switch self {
        case let .displayNotFound(id): return "display \(id) is not in the shareable content"
        case .stopped: return "capture was stopped while it started"
        }
    }
}
