import Accelerate
import AppKit
import CoreMedia
import CoreVideo
import os
import VideoToolbox
import XCTest
@testable import ConnScreen

private let width = 2004
private let height = 2408
private let fps = 60
private let frameCount = 120
private let maxShippingMbps = 30.0
private let pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange

final class EncoderQualityTests: XCTestCase {
    func testRealTimeOnlyWhenQualityTargetAccepted() {
        XCTAssertTrue(VideoEncoder.useRealTime(qualityStatus: noErr))
        XCTAssertFalse(VideoEncoder.useRealTime(qualityStatus: -12900))

        for codec in [VideoCodec.hevc, .h264] {
            let encoder = VideoEncoder(width: width, height: height, fps: fps, codec: codec) { _ in }
            defer { encoder.invalidate() }
            XCTAssertEqual(encoder.open(), noErr)
            XCTAssertEqual(encoder.qualityStatus, noErr, codec.rawValue)
            XCTAssertTrue(encoder.realTimeEnabled, codec.rawValue)
        }
    }

    func testH264FallbackOpensInHardwareWithNewSettings() throws {
        for scene in [Scene.typing, .scrolling] {
            _ = try measureScene(scene, settings: .shipping(for: .h264), codec: .h264)
        }
    }

    func testHEVCRetinaTextQuality() throws {
        var caughtRegression = false
        for scene in [Scene.typing, .scrolling] {
            let baseline = try measureScene(scene, settings: .baseline)
            let shipping = try measureScene(scene, settings: .shipping(for: .hevc))
            let control = try measureScene(scene, settings: .realTimeControl)
            XCTAssertGreaterThanOrEqual(shipping, baseline - 0.5, "\(scene)")
            if control < baseline - 0.5 { caughtRegression = true }
        }
        XCTAssertTrue(caughtRegression, "Scenes must detect the loss from RealTime alone")
    }

    private func measureScene(
        _ scene: Scene, settings: VideoEncoder.Settings, codec: VideoCodec = .hevc
    ) throws -> Double {
        let page = try TextPage(scene: scene)
        let ready = DispatchSemaphore(value: 0)
        let outputs = OSAllocatedUnfairLock(initialState: [VideoEncoder.Output]())
        let encoder = VideoEncoder(width: width, height: height, fps: fps, codec: codec, settings: settings) { output in
            outputs.withLock { $0.append(output) }
            ready.signal()
        }
        defer { encoder.invalidate() }
        XCTAssertEqual(encoder.open(), noErr)
        XCTAssertTrue(encoder.usingHardwareAcceleration, codec.rawValue)
        switch settings {
        case .quality:
            XCTAssertEqual(encoder.qualityStatus, noErr)
            XCTAssertTrue(encoder.realTimeEnabled)
        case .realTimeControl:
            XCTAssertTrue(encoder.realTimeEnabled)
        case .baseline:
            XCTAssertFalse(encoder.realTimeEnabled)
        }

        var decoder: VTDecompressionSession?
        defer { if let decoder { VTDecompressionSessionInvalidate(decoder) } }
        var metrics = StreamMetrics(startNanos: 0)
        var samples = [Double]()
        for index in 0..<frameCount {
            try autoreleasepool {
                let source = try page.frame(index)
                let pts = CMTime(value: Int64(index), timescale: Int32(fps))
                // Match the pipeline's single frame in flight. With no reordering, each
                // callback must belong to this source, including on non-scoring frames.
                let status = encoder.encode(source, pts: pts, forceKeyFrame: index == 0)
                guard status == noErr else { throw GateError.submit(index, status) }
                guard ready.wait(timeout: .now() + 5) == .success else {
                    throw GateError.missingFrame(index)
                }
                let output = try XCTUnwrap(outputs.withLock { $0.popLast() })
                guard case .frame(let frame) = output else {
                    throw GateError.encode(index, output)
                }
                let format = try XCTUnwrap(frame.format)
                if decoder == nil {
                    XCTAssertTrue(frame.isKeyFrame)
                    XCTAssertEqual(CMFormatDescriptionGetMediaSubType(format),
                                   codec == .hevc ? kCMVideoCodecType_HEVC : kCMVideoCodecType_H264)
                    let attributes = [kCVPixelBufferPixelFormatTypeKey as String: pixelFormat]
                    XCTAssertEqual(VTDecompressionSessionCreate(
                        allocator: nil, formatDescription: format, decoderSpecification: nil,
                        imageBufferAttributes: attributes as CFDictionary, outputCallback: nil,
                        decompressionSessionOut: &decoder
                    ), noErr)
                }
                let payload = frame.frame.dropFirst(ScreenProtocol.lengthPrefixBytes + 1)
                let decoded = try decode(payload, format: format, pts: pts, session: XCTUnwrap(decoder))
                if (index + 1).isMultiple(of: 10) {
                    samples.append(try psnrY(source, decoded))
                }
                metrics.recordFrame(
                    payloadBytes: payload.count, encodeNanos: frame.encodeNanos, isKeyFrame: frame.isKeyFrame
                )
            }
        }
        encoder.completeFrames()
        XCTAssertTrue(outputs.withLock { $0.isEmpty })
        XCTAssertEqual(metrics.framesOut, frameCount)
        XCTAssertEqual(samples.count, frameCount / 10)
        let mean = samples.reduce(0, +) / Double(samples.count)
        // Use the media duration, independent of how fast the test runs.
        let seconds = Double(frameCount) / Double(fps)
        if case .quality = settings {
            XCTAssertEqual(encoder.qualityStatus, noErr)
            XCTAssertTrue(encoder.realTimeEnabled)
            let mbps = Double(metrics.outputBytes) * 8 / (seconds * 1_000_000)
            XCTAssertLessThanOrEqual(mbps, maxShippingMbps, "\(codec.rawValue) \(scene) Mbit/s")
        }
        let stats = try XCTUnwrap(metrics.flushSummary(
            nowNanos: UInt64(seconds * 1_000_000_000),
            hardwareEncoder: encoder.usingHardwareAcceleration, codec: codec
        ))
        print("\(scene) \(settings) PSNR-Y=\(String(format: "%.2f", mean)) dB \(stats)")
        return mean
    }

    private enum GateError: Error {
        case submit(Int, OSStatus)
        case missingFrame(Int)
        case encode(Int, VideoEncoder.Output)
        case unexpectedImageFormat
    }

    private func decode(
        _ payload: Data, format: CMFormatDescription, pts: CMTime, session: VTDecompressionSession
    ) throws -> CVPixelBuffer {
        let block = try CMBlockBuffer(length: payload.count)
        try payload.withUnsafeBytes { try block.replaceDataBytes(with: $0) }
        let timing = CMSampleTimingInfo(duration: .invalid, presentationTimeStamp: pts, decodeTimeStamp: .invalid)
        let sample = try CMSampleBuffer(
            dataBuffer: block, formatDescription: format, numSamples: 1,
            sampleTimings: [timing], sampleSizes: [payload.count]
        )
        // With both async and temporal processing disabled the callback runs before return.
        let result = OSAllocatedUnfairLock<CVPixelBuffer?>(uncheckedState: nil)
        let status = VTDecompressionSessionDecodeFrame(session, sampleBuffer: sample, flags: [], infoFlagsOut: nil) {
            status, flags, image, _, _ in
            XCTAssertEqual(status, noErr)
            XCTAssertFalse(flags.contains(.frameDropped))
            result.withLockUnchecked { $0 = image }
        }
        XCTAssertEqual(status, noErr)
        let image = try XCTUnwrap(result.withLockUnchecked { $0 })
        guard CVPixelBufferGetPixelFormatType(image) == pixelFormat,
              CVPixelBufferGetWidthOfPlane(image, 0) == width,
              CVPixelBufferGetHeightOfPlane(image, 0) == height
        else { throw GateError.unexpectedImageFormat }
        return image
    }

    private func psnrY(_ source: CVPixelBuffer, _ decoded: CVPixelBuffer) throws -> Double {
        XCTAssertEqual(CVPixelBufferLockBaseAddress(source, .readOnly), kCVReturnSuccess)
        defer { CVPixelBufferUnlockBaseAddress(source, .readOnly) }
        XCTAssertEqual(CVPixelBufferLockBaseAddress(decoded, .readOnly), kCVReturnSuccess)
        defer { CVPixelBufferUnlockBaseAddress(decoded, .readOnly) }
        let original = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(source, 0))
        let actual = try XCTUnwrap(CVPixelBufferGetBaseAddressOfPlane(decoded, 0))
        var a = [Float](repeating: 0, count: width)
        var b = [Float](repeating: 0, count: width)
        var squaredError = 0.0
        for row in 0..<height {
            let x = original + row * CVPixelBufferGetBytesPerRowOfPlane(source, 0)
            let y = actual + row * CVPixelBufferGetBytesPerRowOfPlane(decoded, 0)
            vDSP_vfltu8(x.assumingMemoryBound(to: UInt8.self), 1, &a, 1, vDSP_Length(width))
            vDSP_vfltu8(y.assumingMemoryBound(to: UInt8.self), 1, &b, 1, vDSP_Length(width))
            var sum: Float = 0
            vDSP_distancesq(a, 1, b, 1, &sum, vDSP_Length(width))
            squaredError += Double(sum)
        }
        return 10 * log10(255 * 255 * Double(width * height) / squaredError)
    }
}

private enum Scene {
    case typing, scrolling
}

/// Draw a two-pane document once at 2x. Move the viewport by three pixels per frame
/// or append one glyph to the editor above the document.
private final class TextPage {
    private let scene: Scene
    private let context: CGContext
    private let letters = Array("TheQuickBrownFoxJumpsOverTheLazyDog0123456789")
    private var conversion = vImage_ARGBToYpCbCr()

    init(scene: Scene) throws {
        self.scene = scene
        let rows = height + 3 * frameCount
        context = try XCTUnwrap(CGContext(
            data: nil, width: width, height: rows, bitsPerComponent: 8, bytesPerRow: width * 4,
            space: CGColorSpaceCreateDeviceRGB(), bitmapInfo: CGImageAlphaInfo.noneSkipFirst.rawValue
        ))
        var range = vImage_YpCbCrPixelRange(
            Yp_bias: 0, CbCr_bias: 128, YpRangeMax: 255, CbCrRangeMax: 255,
            YpMax: 255, YpMin: 0, CbCrMax: 255, CbCrMin: 1
        )
        XCTAssertEqual(vImageConvert_ARGBToYpCbCr_GenerateConversion(
            kvImage_ARGBToYpCbCrMatrix_ITU_R_601_4, &range, &conversion,
            kvImageARGB8888, kvImage420Yp8_CbCr8, 0
        ), kvImageNoError)

        let text = [
            "Review changes    ⇧⌘R     Files, folders and workspace settings",
            "let position = CGPoint(x: origin.x + offset, y: row * lineHeight)",
            "The quick brown fox jumps over the lazy dog.  0123456789",
            "Search in project   /src/views/Editor.swift    42 matches",
            "I l 1 | punctuation: !?.,;  @2x   [options]   (value) -> Bool"
        ]
        for pane in 0...1 {
            let left = pane * width / 2
            let dark = pane == 1
            context.setFillColor(gray: dark ? 0.08 : 0.98, alpha: 1)
            context.fill(CGRect(x: left, y: 0, width: width / 2, height: rows))
            let ink = NSColor(white: dark ? 0.96 : 0.1, alpha: 1)
            let accent = dark ? NSColor.cyan : NSColor.systemBlue
            for row in 0..<(rows / 34) {
                let font = NSFont.systemFont(ofSize: CGFloat(2 * (11 + row % 3)), weight: row % 2 == 0 ? .thin : .regular)
                draw("\(row + 1)    \(text[row % text.count])", x: left + 18, y: 100 + 34 * row,
                     font: font, color: row % 4 == 1 ? accent : ink)
            }
        }
    }

    private func draw(_ text: String, x: Int, y: Int, font: NSFont, color: NSColor) {
        let line = CTLineCreateWithAttributedString(NSAttributedString(
            string: text, attributes: [.font: font, .foregroundColor: color]
        ))
        context.textPosition = CGPoint(x: x, y: context.height - y)
        CTLineDraw(line, context)
    }

    func frame(_ index: Int) throws -> CVPixelBuffer {
        if scene == .typing {
            draw(String(letters[index % letters.count]), x: 18 + index % 60 * 16, y: 28 + index / 60 * 32,
                 font: .monospacedSystemFont(ofSize: 24, weight: .light), color: .black)
        }
        let offset = scene == .scrolling ? index * 3 : 0
        var pixels: CVPixelBuffer?
        let attributes = [kCVPixelBufferIOSurfacePropertiesKey as String: [:]] as CFDictionary
        XCTAssertEqual(CVPixelBufferCreate(nil, width, height, pixelFormat, attributes, &pixels), kCVReturnSuccess)
        let buffer = try XCTUnwrap(pixels)
        XCTAssertEqual(CVPixelBufferLockBaseAddress(buffer, []), kCVReturnSuccess)
        defer { CVPixelBufferUnlockBaseAddress(buffer, []) }
        var rgb = vImage_Buffer(
            data: try XCTUnwrap(context.data) + offset * context.bytesPerRow,
            height: vImagePixelCount(height), width: vImagePixelCount(width), rowBytes: context.bytesPerRow
        )
        func plane(_ index: Int) -> vImage_Buffer {
            vImage_Buffer(
                data: CVPixelBufferGetBaseAddressOfPlane(buffer, index),
                height: vImagePixelCount(CVPixelBufferGetHeightOfPlane(buffer, index)),
                width: vImagePixelCount(CVPixelBufferGetWidthOfPlane(buffer, index)),
                rowBytes: CVPixelBufferGetBytesPerRowOfPlane(buffer, index)
            )
        }
        var luma = plane(0)
        var chroma = plane(1)
        XCTAssertEqual(vImageConvert_ARGB8888To420Yp8_CbCr8(
            &rgb, &luma, &chroma, &conversion, [0, 1, 2, 3], 0
        ), kvImageNoError)
        return buffer
    }
}
