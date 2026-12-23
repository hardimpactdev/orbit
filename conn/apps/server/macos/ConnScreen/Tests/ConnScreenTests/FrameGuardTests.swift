import CoreMedia
import CoreVideo
import VideoToolbox
import XCTest
@testable import ConnScreen

final class FrameGuardTests: XCTestCase {
    func testKeepsAtMostOneFrameInFlightAndDropsOlderPending() {
        var guardState = FrameGuard<Int>()
        XCTAssertFalse(guardState.inFlight)

        switch guardState.submit(1) {
        case let .encodeNow(frame):
            XCTAssertEqual(frame, 1)
        case .queued:
            XCTFail("first frame should encode immediately")
        }
        XCTAssertTrue(guardState.inFlight)

        switch guardState.submit(2) {
        case let .queued(droppedPrevious):
            XCTAssertFalse(droppedPrevious)
        case .encodeNow:
            XCTFail("second frame must wait for first")
        }

        switch guardState.submit(3) {
        case let .queued(droppedPrevious):
            XCTAssertTrue(droppedPrevious)
        case .encodeNow:
            XCTFail("third frame must wait for first")
        }

        // Finishing first pops the newest pending frame (3) and keeps inFlight true.
        XCTAssertEqual(guardState.finish(), 3)
        XCTAssertTrue(guardState.inFlight)

        // Finishing third returns nil and marks idle.
        XCTAssertNil(guardState.finish())
        XCTAssertFalse(guardState.inFlight)
    }

    func testEnqueueIfIdleDoesNotOverwriteNewerPendingFrame() {
        var guardState = FrameGuard<Int>()
        XCTAssertEqual(guardState.enqueueIfIdle(10), 10)
        XCTAssertTrue(guardState.inFlight)

        // While in flight with nothing pending, enqueueIfIdle stores the frame.
        XCTAssertNil(guardState.enqueueIfIdle(20))

        // A newer captured frame replaces 20; a subsequent enqueueIfIdle must not overwrite it.
        if case let .queued(droppedPrevious) = guardState.submit(30) {
            XCTAssertTrue(droppedPrevious)
        } else {
            XCTFail("expected queued")
        }
        XCTAssertNil(guardState.enqueueIfIdle(99))
        XCTAssertEqual(guardState.finish(), 30)
    }

    func testCancelInFlightAndReset() {
        var guardState = FrameGuard<Int>()
        _ = guardState.submit(1)
        guardState.cancelInFlight()
        XCTAssertFalse(guardState.inFlight)

        _ = guardState.submit(2)
        _ = guardState.submit(3)
        guardState.reset()
        XCTAssertFalse(guardState.inFlight)
        XCTAssertNil(guardState.finish())
    }

    func testStreamMetricsSummaryAndIdleSilence() {
        var metrics = StreamMetrics(startNanos: 1_000_000_000)
        // 20 frames over 1.0 s: encode latencies 1..20 ms, 125_000 bytes total = 1.00 Mbit/s.
        for i in 1...20 {
            metrics.recordFrame(
                payloadBytes: 6_250,
                encodeNanos: UInt64(i) * 1_000_000,
                isKeyFrame: i == 1
            )
        }
        metrics.recordGuardDrop()
        metrics.recordGuardDrop()

        let summary = metrics.flushSummary(nowNanos: 2_000_000_000, hardwareEncoder: true, codec: .hevc)
        XCTAssertEqual(
            summary,
            "stats: codec=hevc fps=20.0 encode_p50_ms=10.0 encode_p95_ms=19.0 dropped=2 keyframes=1 mbps=1.00 hw=true"
        )

        // An idle second with no encoded frames produces no log line.
        XCTAssertNil(metrics.flushSummary(nowNanos: 3_000_000_000, hardwareEncoder: false, codec: .h264))
    }

    func testEncoderOpensAndReadsHardwareAccelerationFlag() {
        let encoder = VideoEncoder(width: 640, height: 480, fps: 60, codec: .h264) { _ in }
        let status = encoder.open()
        defer { encoder.invalidate() }
        XCTAssertEqual(status, noErr)
        // Do not assert hardware == true: CI VMs may lack a hardware encoder.
        connLog("testEncoderOpensAndReadsHardwareAccelerationFlag: codec=\(encoder.codec.rawValue) hw=\(encoder.usingHardwareAcceleration)")
    }

    func testSoftwareEncoderDeliversEachFrameWithoutNextFrame() {
        for codec in [VideoCodec.h264, VideoCodec.hevc] {
            let semaphore = DispatchSemaphore(value: 0)
            let lock = NSLock()
            var delivered = 0
            var keyFrames = 0
            var configRecords = 0
            let encoder = VideoEncoder(width: 320, height: 240, fps: 60, codec: codec, preferHardware: false) { output in
                if case let .frame(frame) = output {
                    lock.lock()
                    delivered += 1
                    if frame.isKeyFrame {
                        keyFrames += 1
                        if let format = frame.format, DecoderConfig.record(for: codec, from: format) != nil {
                            configRecords += 1
                        }
                    }
                    lock.unlock()
                    semaphore.signal()
                }
            }
            XCTAssertEqual(encoder.open(), noErr, "software \(codec.rawValue) encoder must open")
            defer { encoder.invalidate() }
            XCTAssertFalse(encoder.usingHardwareAcceleration)

            var pixelBuffer: CVPixelBuffer?
            XCTAssertEqual(
                CVPixelBufferCreate(
                    kCFAllocatorDefault,
                    320,
                    240,
                    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                    nil,
                    &pixelBuffer
                ),
                kCVReturnSuccess
            )
            guard let buffer = pixelBuffer else { return }

            for i in 0..<3 {
                let pts = CMTime(value: Int64(i), timescale: 60)
                XCTAssertEqual(encoder.encode(buffer, pts: pts, forceKeyFrame: i == 0), noErr)
                let result = semaphore.wait(timeout: .now() + .seconds(2))
                XCTAssertEqual(result, .success, "software \(codec.rawValue) encoder stalled on frame \(i)")
            }

            lock.lock()
            let finalDelivered = delivered
            let finalKeyFrames = keyFrames
            let finalConfigRecords = configRecords
            lock.unlock()
            XCTAssertEqual(finalDelivered, 3, "\(codec.rawValue) must deliver all 3 frames")
            XCTAssertEqual(finalKeyFrames, 1, "\(codec.rawValue) must emit 1 keyframe")
            XCTAssertEqual(finalConfigRecords, 1, "\(codec.rawValue) keyframe must produce a decoder config record")
        }
    }

    func testEncoderDoesNotEmitPeriodicKeyframes() {
        for codec in [VideoCodec.h264, VideoCodec.hevc] {
            let lock = NSLock()
            let ready = DispatchSemaphore(value: 0)
            var frameCount = 0
            var keyframeCount = 0
            var firstRecord: Data?
            let encoder = VideoEncoder(width: 320, height: 240, fps: 60, codec: codec) { output in
                if case let .frame(frame) = output {
                    lock.lock()
                    frameCount += 1
                    if frame.isKeyFrame {
                        keyframeCount += 1
                        if firstRecord == nil, let format = frame.format {
                            firstRecord = DecoderConfig.record(for: codec, from: format)
                        }
                    }
                    lock.unlock()
                }
                ready.signal()
            }
            XCTAssertEqual(encoder.open(), noErr, "\(codec.rawValue) encoder must open")
            defer { encoder.invalidate() }

            var pixelBuffer: CVPixelBuffer?
            let createStatus = CVPixelBufferCreate(
                kCFAllocatorDefault,
                320,
                240,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                nil,
                &pixelBuffer
            )
            XCTAssertEqual(createStatus, kCVReturnSuccess)
            guard let buffer = pixelBuffer else { return }

            // Encode 65 moving frames (1.08 s at 60 fps, well inside the 30 s backstop); only frame 0 should be a keyframe.
            for i in 0..<65 {
                CVPixelBufferLockBaseAddress(buffer, [])
                if let base = CVPixelBufferGetBaseAddressOfPlane(buffer, 0) {
                    let bpr = CVPixelBufferGetBytesPerRowOfPlane(buffer, 0)
                    memset(base, Int32((i * 11) % 200), bpr * 240)
                    let band = (i * 3) % 220
                    memset(base.advanced(by: band * bpr), 255, bpr * 12)
                }
                CVPixelBufferUnlockBaseAddress(buffer, [])
                let pts = CMTime(value: Int64(i), timescale: 60)
                XCTAssertEqual(encoder.encode(buffer, pts: pts, forceKeyFrame: i == 0), noErr)
                // As in the pipeline, finish this frame before reusing the buffer
                // or changing the session's quality for the next frame.
                guard ready.wait(timeout: .now() + 5) == .success else {
                    return XCTFail("\(codec.rawValue) stalled on frame \(i)")
                }
            }
            encoder.completeFrames()

            lock.lock()
            let finalFrames = frameCount
            let finalKeyframes = keyframeCount
            let record = firstRecord
            lock.unlock()
            XCTAssertEqual(finalFrames, 65, "\(codec.rawValue) must output 65 frames")
            XCTAssertEqual(finalKeyframes, 1, "\(codec.rawValue) periodic keyframes must stay disabled within 30 s")
            XCTAssertNotNil(record, "\(codec.rawValue) keyframe must produce a decoder config record")
        }
    }

    func testDroppedForcedKeyframeRecoversOnStaticScreenWithoutNewCaptures() {
        final class RecordingSink: VideoSink {
            var onKeyFrame: (() -> Void)?
            var keyFrames = 0
            var avcConfigs = 0
            var deltaFrames = 0

            func pipelineSend(_ message: HelperMessage) {}
            func pipelineDisplayWillChange() {}
            func pipelineSend(_ kind: Connection.Kind, frame: Data) {
                switch kind {
                case .avcConfig: avcConfigs += 1
                case .keyFrame:
                    keyFrames += 1
                    onKeyFrame?()
                case .deltaFrame: deltaFrames += 1
                case .json: break
                }
            }
        }

        final class DropFirstForcedEncoder: FrameEncoder {
            let codec: VideoCodec
            let usingHardwareAcceleration = false
            private let queue: DispatchQueue
            private let real: VideoEncoder
            private let deliver: (VideoEncoder.Output) -> Void
            private var droppedOnce = false
            private(set) var forcedCalls = 0

            init(
                queue: DispatchQueue,
                width: Int,
                height: Int,
                codec: VideoCodec = .hevc,
                deliver: @escaping (VideoEncoder.Output) -> Void
            ) {
                self.codec = codec
                self.queue = queue
                self.deliver = deliver
                self.real = VideoEncoder(width: width, height: height, fps: 60, codec: codec, preferHardware: false) { output in
                    queue.async { deliver(output) }
                }
                XCTAssertEqual(real.open(), noErr)
            }

            func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus {
                if forceKeyFrame {
                    forcedCalls += 1
                    if !droppedOnce {
                        droppedOnce = true
                        queue.async { self.deliver(.dropped) }
                        return noErr
                    }
                }
                return real.encode(pixelBuffer, pts: pts, forceKeyFrame: forceKeyFrame)
            }

            func invalidate() {
                real.invalidate()
            }
        }

        var pixelBuffer: CVPixelBuffer?
        XCTAssertEqual(
            CVPixelBufferCreate(
                kCFAllocatorDefault,
                320,
                240,
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
                nil,
                &pixelBuffer
            ),
            kCVReturnSuccess
        )
        guard let buffer = pixelBuffer else { return }

        // 1. Initial forced IDR dropped on a static screen (no subsequent captures).
        let queue1 = DispatchQueue(label: "test.static.initial")
        let pipeline1 = VideoPipeline(queue: queue1, owner: 1)
        let sink1 = RecordingSink()
        let initialIDR = expectation(description: "initial dropped forced IDR retries without new captures")
        sink1.onKeyFrame = { initialIDR.fulfill() }
        pipeline1.sink = sink1
        let encoder1 = DropFirstForcedEncoder(queue: queue1, width: 320, height: 240) { output in
            pipeline1.deliverEncodedForTesting(output)
        }
        defer { queue1.sync { encoder1.invalidate() } }

        queue1.async {
            pipeline1.startForTesting(encoder: encoder1, width: 320, height: 240, forceKeyFrame: true, awaitingKeyFrame: true)
            pipeline1.deliverCapturedForTesting(buffer)
        }
        wait(for: [initialIDR], timeout: 2.0)
        queue1.sync {
            XCTAssertEqual(encoder1.forcedCalls, 2)
            XCTAssertEqual(sink1.avcConfigs, 1)
            XCTAssertEqual(sink1.keyFrames, 1)
        }

        // 2. Mid-stream requestKeyframe() dropped on a static screen retries via the 250 ms throttle.
        let queue2 = DispatchQueue(label: "test.static.midstream")
        let pipeline2 = VideoPipeline(queue: queue2, owner: 2)
        let sink2 = RecordingSink()
        let seedDone = expectation(description: "initial seed frame encoded")
        let throttledIDR = expectation(description: "mid-stream dropped forced IDR retries after 250 ms")
        sink2.onKeyFrame = { seedDone.fulfill() }
        pipeline2.sink = sink2
        let encoder2 = DropFirstForcedEncoder(queue: queue2, width: 320, height: 240) { output in
            pipeline2.deliverEncodedForTesting(output)
        }
        defer { queue2.sync { encoder2.invalidate() } }

        queue2.async {
            pipeline2.startForTesting(encoder: encoder2, width: 320, height: 240, forceKeyFrame: false, awaitingKeyFrame: false)
            // Seed `latest` with one capture (the encoder's first frame is an IDR), then stop capturing.
            pipeline2.deliverCapturedForTesting(buffer)
        }
        wait(for: [seedDone], timeout: 2.0)

        var requestStarted: UInt64 = 0
        queue2.async {
            sink2.onKeyFrame = { throttledIDR.fulfill() }
            requestStarted = DispatchTime.now().uptimeNanoseconds
            pipeline2.requestKeyframe()
        }
        wait(for: [throttledIDR], timeout: 2.0)
        let elapsedMs = Double(DispatchTime.now().uptimeNanoseconds &- requestStarted) / 1_000_000.0
        queue2.sync {
            XCTAssertGreaterThanOrEqual(elapsedMs, 200.0, "retry should respect the 250 ms throttle")
            XCTAssertEqual(encoder2.forcedCalls, 2)
            XCTAssertEqual(sink2.avcConfigs, 2)
            XCTAssertEqual(sink2.keyFrames, 2)
        }
    }

    func testHEVCKeyframeDetectionCoversIRAPAndRejectsDeltasAndMalformed() {
        func hvcc(_ nals: [(nalType: UInt8, body: [UInt8])]) -> Data {
            var data = Data()
            for (nalType, body) in nals {
                let len = UInt32(2 + body.count)
                data.append(UInt8((len >> 24) & 0xFF))
                data.append(UInt8((len >> 16) & 0xFF))
                data.append(UInt8((len >> 8) & 0xFF))
                data.append(UInt8(len & 0xFF))
                // HEVC 2-byte NAL header: forbidden=0, nal_unit_type (6 bits), layer_id=0, tid=1.
                data.append((nalType & 0x3F) << 1)
                data.append(0x01)
                data.append(contentsOf: body)
            }
            return data
        }

        // All HEVC IRAP types: BLA (16-18), IDR_W_RADL (19), IDR_N_LP (20), CRA_NUT (21).
        for irap: UInt8 in [16, 17, 18, 19, 20, 21] {
            XCTAssertTrue(
                VideoEncoder.containsHEVCKeyFrameNAL(hvcc([(irap, [0xAA, 0xBB])])),
                "HEVC NAL type \(irap) must be detected as a keyframe"
            )
        }
        // Prefix AUD (35) and PREFIX_SEI (39) before CRA (21) or IDR (19).
        XCTAssertTrue(
            VideoEncoder.containsHEVCKeyFrameNAL(hvcc([(35, [0x10]), (39, [0x01, 0x02]), (21, [0xFF])])),
            "CRA preceded by AUD/SEI must be detected as a keyframe"
        )
        XCTAssertTrue(
            VideoEncoder.containsHEVCKeyFrameNAL(hvcc([(39, [0x01]), (19, [0xEE])])),
            "IDR preceded by SEI must be detected as a keyframe"
        )

        // Non-IRAP slices: TRAIL_N (0), TRAIL_R (1), TSA_R (3), STSA_R (5), RADL_R (7), RASL_R (9).
        for delta: UInt8 in [0, 1, 3, 5, 7, 9] {
            XCTAssertFalse(
                VideoEncoder.containsHEVCKeyFrameNAL(hvcc([(delta, [0x11, 0x22])])),
                "HEVC NAL type \(delta) must not be a keyframe"
            )
        }
        XCTAssertFalse(
            VideoEncoder.containsHEVCKeyFrameNAL(hvcc([(35, [0x10]), (39, [0x01]), (1, [0x22])])),
            "TRAIL_R preceded by AUD/SEI must not be a keyframe"
        )
        // Parameter sets alone without an IRAP VCL slice are not keyframes.
        XCTAssertFalse(
            VideoEncoder.containsHEVCKeyFrameNAL(hvcc([(32, [0x01]), (33, [0x02]), (34, [0x03])]))
        )
        // Empty, zero-length, and truncated payloads must not crash or false-positive.
        XCTAssertFalse(VideoEncoder.containsHEVCKeyFrameNAL(Data()))
        XCTAssertFalse(VideoEncoder.containsHEVCKeyFrameNAL(Data([0, 0, 0, 0])))
        XCTAssertFalse(VideoEncoder.containsHEVCKeyFrameNAL(Data([0, 0, 0, 99, 19 << 1, 0x01])))
    }

    func testCodecNegotiationAndFallbackToH264() throws {
        final class StubEncoder: FrameEncoder {
            let codec: VideoCodec
            let usingHardwareAcceleration: Bool
            private(set) var invalidated = false
            init(codec: VideoCodec, usingHardwareAcceleration: Bool = true) {
                self.codec = codec
                self.usingHardwareAcceleration = usingHardwareAcceleration
            }
            func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus { noErr }
            func invalidate() { invalidated = true }
        }

        final class ConfigSink: VideoSink {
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

        let fakeDisplay = DisplayGeometry(id: 1, logicalWidth: 1440, logicalHeight: 900, pixelWidth: 2880, pixelHeight: 1800)

        // 1. Old client (no codecs) -> H.264; new client (["hevc", "h264"]) -> HEVC;
        //    subsequent configure without codecs preserves HEVC; ["h264"] switches back to H.264.
        var attempted: [VideoCodec] = []
        let queue1 = DispatchQueue(label: "test.codec.negotiation")
        let sink1 = ConfigSink()
        let pipeline1 = VideoPipeline(
            queue: queue1,
            owner: 10,
            encoderFactory: { codec, _, _, _, _ in
                attempted.append(codec)
                return (StubEncoder(codec: codec), noErr)
            },
            displayProvider: { _ in fakeDisplay }
        )
        pipeline1.sink = sink1
        queue1.sync {
            pipeline1.applyConfigurationForTesting()
            pipeline1.reconfigure(ConfigureRequest(codecs: [.hevc, .h264]))
            pipeline1.reconfigure(ConfigureRequest(fps: 30))
            pipeline1.reconfigure(ConfigureRequest(codecs: [.h264]))
        }
        XCTAssertEqual(sink1.configs.map(\.codec), [.h264, .hevc, .hevc, .h264])
        XCTAssertEqual(attempted, [.h264, .hevc, .hevc, .h264])
        XCTAssertTrue(sink1.errors.isEmpty)

        // 2. HEVC session creation fails -> automatic fallback to H.264 with no encoder_failed error.
        var fallbackAttempts: [VideoCodec] = []
        let queue2 = DispatchQueue(label: "test.codec.fallback")
        let sink2 = ConfigSink()
        let pipeline2 = VideoPipeline(
            queue: queue2,
            owner: 11,
            encoderFactory: { codec, _, _, _, _ in
                fallbackAttempts.append(codec)
                if codec == .hevc {
                    return (nil, OSStatus(kVTCouldNotFindVideoEncoderErr))
                }
                return (StubEncoder(codec: codec), noErr)
            },
            displayProvider: { _ in fakeDisplay }
        )
        pipeline2.sink = sink2
        queue2.sync {
            pipeline2.applyConfigurationForTesting()
            pipeline2.reconfigure(ConfigureRequest(codecs: [.hevc, .h264]))
        }
        XCTAssertEqual(sink2.configs.map(\.codec), [.h264, .h264])
        XCTAssertEqual(fallbackAttempts, [.h264, .hevc, .h264])
        XCTAssertTrue(sink2.errors.isEmpty)

        // 3. Software-only HEVC opens with noErr -> invalidated and falls back to H.264
        //    (H.264 keeps its software path).
        var swAttempts: [VideoCodec] = []
        var swHevcEncoder: StubEncoder?
        let queue3 = DispatchQueue(label: "test.codec.software-hevc-fallback")
        let sink3 = ConfigSink()
        let pipeline3 = VideoPipeline(
            queue: queue3,
            owner: 12,
            encoderFactory: { codec, _, _, _, _ in
                swAttempts.append(codec)
                let stub = StubEncoder(codec: codec, usingHardwareAcceleration: false)
                if codec == .hevc { swHevcEncoder = stub }
                return (stub, noErr)
            },
            displayProvider: { _ in fakeDisplay }
        )
        pipeline3.sink = sink3
        queue3.sync {
            pipeline3.applyConfigurationForTesting()
            pipeline3.reconfigure(ConfigureRequest(codecs: [.hevc, .h264]))
        }
        XCTAssertEqual(sink3.configs.map(\.codec), [.h264, .h264])
        XCTAssertEqual(swAttempts, [.h264, .hevc, .h264])
        XCTAssertEqual(swHevcEncoder?.invalidated, true, "rejected software HEVC encoder must be invalidated")
        XCTAssertTrue(sink3.errors.isEmpty)

        // 4. Wire JSON decoding: absent codecs, unknown codecs ignored, and config serializes codec.
        let oldConfigure = try JSONDecoder().decode(
            ClientMessage.self,
            from: Data(#"{"type":"configure","max_width":2880,"max_height":1800,"fps":60}"#.utf8)
        )
        if case let .configure(req) = oldConfigure {
            XCTAssertNil(req.codecs)
        } else {
            XCTFail("expected configure")
        }

        let futureConfigure = try JSONDecoder().decode(
            ClientMessage.self,
            from: Data(#"{"type":"configure","codecs":["av1","hevc","h264"]}"#.utf8)
        )
        if case let .configure(req) = futureConfigure {
            XCTAssertEqual(req.codecs, [.hevc, .h264])
        } else {
            XCTFail("expected configure")
        }

        let encodedConfig = try JSONEncoder().encode(HelperMessage.config(StreamConfig(
            epoch: 2,
            displayID: 1,
            logicalWidth: 1440,
            logicalHeight: 900,
            encodedWidth: 2880,
            encodedHeight: 1800,
            scale: 2.0,
            mode: .fixed,
            codec: .hevc
        )))
        let decodedObj = try XCTUnwrap(JSONSerialization.jsonObject(with: encodedConfig) as? [String: Any])
        XCTAssertEqual(decodedObj["codec"] as? String, "hevc")
    }
}
