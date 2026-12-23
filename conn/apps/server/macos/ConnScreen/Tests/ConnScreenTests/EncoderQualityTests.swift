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
private let shortRun = 120
private let maxShippingMbps = 30.0
private let pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarFullRange

final class EncoderQualityTests: XCTestCase {
    func testDefaultEncoderRetainsBaseline() {
        for codec in [VideoCodec.hevc, .h264] {
            let encoder = VideoEncoder(width: width, height: height, fps: fps, codec: codec) { _ in }
            defer { encoder.invalidate() }
            XCTAssertEqual(encoder.open(), noErr)
            XCTAssertTrue(encoder.usingHardwareAcceleration)
            XCTAssertFalse(encoder.realTimeEnabled)
            XCTAssertNil(encoder.qualityStatus)
        }
    }

    func testRealTimeOnlyWhenQualityTargetAccepted() {
        XCTAssertTrue(VideoEncoder.useRealTime(qualityStatus: noErr))
        XCTAssertFalse(VideoEncoder.useRealTime(qualityStatus: -12900))

        for codec in [VideoCodec.hevc, .h264] {
            let encoder = VideoEncoder(
                width: width, height: height, fps: fps, codec: codec, settings: .realTimeCandidate
            ) { _ in }
            defer { encoder.invalidate() }
            XCTAssertEqual(encoder.open(), noErr)
            XCTAssertEqual(encoder.qualityStatus, noErr, codec.rawValue)
            XCTAssertTrue(encoder.realTimeEnabled, codec.rawValue)
        }
    }

    func testRejectedQualityChangeReopensOnceInHardware() throws {
        for codec in [VideoCodec.hevc, .h264] {
            var attempts = 0
            let ready = DispatchSemaphore(value: 0)
            let outputs = OSAllocatedUnfairLock(initialState: [VideoEncoder.Output]())
            let encoder = VideoEncoder(
                width: width, height: height, fps: fps, codec: codec, settings: .realTimeCandidate,
                applyQuality: { session, target in
                    attempts += 1
                    guard attempts == 1 else { return -12900 }
                    return VTSessionSetProperty(
                        session, key: kVTCompressionPropertyKey_Quality, value: NSNumber(value: target)
                    )
                }
            ) { output in
                outputs.withLock { $0.append(output) }
                ready.signal()
            }
            defer { encoder.invalidate() }
            XCTAssertEqual(encoder.open(), noErr)
            XCTAssertTrue(encoder.realTimeEnabled)
            let page = try TextPage(scene: .typing)
            for index in 0..<3 {
                let pts = CMTime(value: Int64(index), timescale: Int32(fps))
                XCTAssertEqual(try encoder.encode(page.frame(index), pts: pts, forceKeyFrame: index == 0), noErr)
                guard ready.wait(timeout: .now() + 5) == .success else { throw GateError.missingFrame(index) }
                let output = try XCTUnwrap(outputs.withLock { $0.popLast() })
                guard case .frame(let frame) = output else { throw GateError.encode(index, output) }
                XCTAssertEqual(frame.isKeyFrame, index < 2)
                XCTAssertEqual(encoder.realTimeEnabled, index == 0)
                XCTAssertTrue(encoder.usingHardwareAcceleration)
            }
            XCTAssertEqual(encoder.qualityStatus, -12900)
            XCTAssertEqual(attempts, 2)
        }
    }

    func testH264FallbackOpensInHardwareWithNewSettings() throws {
        try checkQuality(codec: .h264)
    }

    func testHEVCRetinaTextQuality() throws {
        try checkQuality(codec: .hevc)
    }

    private func checkQuality(codec: VideoCodec) throws {
        var caughtRegression = false
        for scene in Scene.allCases {
            let baseline = try measureScene(scene, settings: .baseline, codec: codec)
            let candidate = try measureScene(scene, settings: .realTimeCandidate, codec: codec)
            let control = try measureScene(scene, settings: .realTimeControl, codec: codec)
            for i in baseline.indices {
                let label = "\(codec.rawValue) \(scene) after \(baseline[i].frames) frames"
                XCTAssertGreaterThanOrEqual(candidate[i].even, baseline[i].even - 0.5, label + " even")
                XCTAssertGreaterThanOrEqual(candidate[i].odd, baseline[i].odd - 0.5, label + " odd")
                XCTAssertLessThanOrEqual(baseline[i].mbps, maxShippingMbps, label + " baseline")
                XCTAssertLessThanOrEqual(candidate[i].mbps, maxShippingMbps, label + " real-time")
                if control[i].odd < baseline[i].odd - 0.5 { caughtRegression = true }
            }
        }
        XCTAssertTrue(caughtRegression, "Scenes must detect the loss from RealTime alone for \(codec.rawValue)")
    }

    private func measureScene(
        _ scene: Scene, settings: VideoEncoder.Settings, codec: VideoCodec
    ) throws -> [Score] {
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
        var scores = [Score]()
        for index in 0..<scene.frameCount {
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
                // Keep every tenth frame and score its neighbour separately so
                // neither temporal layer can hide a regression in the other.
                if index % 10 >= 8 {
                    samples.append(try psnrY(source, decoded))
                }
                metrics.recordFrame(
                    payloadBytes: payload.count, encodeNanos: frame.encodeNanos, isKeyFrame: frame.isKeyFrame
                )
            }
            let count = index + 1
            // Keep the original two-second check while the same stream converges.
            if count == shortRun || count == scene.frameCount {
                XCTAssertEqual(metrics.framesOut, count)
                XCTAssertEqual(samples.count, count / 5)
                let score = Score(samples: samples, metrics: metrics, count: count)
                scores.append(score)
                var snapshot = metrics
                let stats = try XCTUnwrap(snapshot.flushSummary(
                    nowNanos: UInt64(count) * 1_000_000_000 / UInt64(fps),
                    hardwareEncoder: encoder.usingHardwareAcceleration, codec: codec
                ))
                print("\(scene) \(count) \(settings) PSNR-Y=\(score) dB \(stats)")
            }
        }
        encoder.completeFrames()
        XCTAssertTrue(outputs.withLock { $0.isEmpty })
        XCTAssertEqual(metrics.framesOut, scene.frameCount)
        if case .quality = settings {
            XCTAssertEqual(encoder.qualityStatus, noErr)
            XCTAssertTrue(encoder.realTimeEnabled)
        }
        return scores
    }

    private struct Score: CustomStringConvertible {
        let frames: Int
        let even: Double
        let odd: Double
        let mbps: Double

        init(samples: [Double], metrics: StreamMetrics, count: Int) {
            func mean(_ offset: Int) -> Double {
                stride(from: offset, to: samples.count, by: 2).reduce(0.0) { $0 + samples[$1] }
                    / Double(samples.count / 2)
            }
            frames = count
            even = mean(0)
            odd = mean(1)
            mbps = Double(metrics.outputBytes) * 8 * Double(fps) / Double(count) / 1_000_000
        }

        var description: String {
            String(format: "%.2f (even %.2f, odd %.2f)", (even + odd) / 2, even, odd)
        }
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

private enum Scene: CaseIterable {
    case typing, scrolling, pageChange

    var frameCount: Int { self == .scrolling ? 600 : shortRun }
}

/// Draw a two-pane document at 2x. Page changes reveal an entirely new viewport
/// after the opening keyframe, without requesting a second keyframe.
private final class TextPage {
    private let scene: Scene
    private let context: CGContext
    private let letters = Array("TheQuickBrownFoxJumpsOverTheLazyDog0123456789")
    private var conversion = vImage_ARGBToYpCbCr()

    init(scene: Scene) throws {
        self.scene = scene
        let rows = scene == .pageChange ? 2 * height : height + 3 * scene.frameCount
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
        let offset: Int
        switch scene {
        case .typing: offset = 0
        case .scrolling: offset = index * 3
        case .pageChange: offset = index == 0 ? 0 : height
        }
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
