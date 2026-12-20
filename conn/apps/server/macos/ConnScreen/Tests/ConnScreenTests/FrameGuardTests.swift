import CoreMedia
import CoreVideo
import XCTest
@testable import ConnScreen

final class FrameGuardTests: XCTestCase {
    func testKeepsAtMostOneFrameInFlightAndDropsOlderPending() {
        var guardState = FrameGuard<Int>()
        XCTAssertFalse(guardState.inFlight)

        // First frame encodes immediately.
        switch guardState.submit(1) {
        case let .encodeNow(frame):
            XCTAssertEqual(frame, 1)
        case .queued:
            XCTFail("first frame should encode immediately")
        }
        XCTAssertTrue(guardState.inFlight)

        // Second frame queues while first is in flight, no drop yet.
        switch guardState.submit(2) {
        case let .queued(droppedPrevious):
            XCTAssertFalse(droppedPrevious)
        case .encodeNow:
            XCTFail("second frame must wait for first")
        }

        // Third frame replaces second and records a drop.
        switch guardState.submit(3) {
        case let .queued(droppedPrevious):
            XCTAssertTrue(droppedPrevious)
        case .encodeNow:
            XCTFail("third frame must wait for first")
        }

        // Finishing first pops the newest pending frame (3) and keeps inFlight true.
        XCTAssertEqual(guardState.finish(), 3)
        XCTAssertTrue(guardState.inFlight)
        XCTAssertFalse(guardState.hasPending)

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
        XCTAssertTrue(guardState.hasPending)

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
        XCTAssertFalse(guardState.hasPending)
        XCTAssertNil(guardState.finish())
    }

    func testStreamMetricsSummaryAndReset() {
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

        let summary = metrics.flushSummary(nowNanos: 2_000_000_000, hardwareEncoder: true)
        XCTAssertEqual(
            summary,
            "stats: fps=20.0 encode_p50_ms=10.0 encode_p95_ms=19.0 dropped=2 keyframes=1 mbps=1.00 hw=true"
        )

        // Next window starts fresh.
        let empty = metrics.flushSummary(nowNanos: 3_000_000_000, hardwareEncoder: false)
        XCTAssertEqual(
            empty,
            "stats: fps=0.0 encode_p50_ms=0.0 encode_p95_ms=0.0 dropped=0 keyframes=0 mbps=0.00 hw=false"
        )
    }

    func testConfigMessageEncodesOptionalHardwareEncoderField() throws {
        let withHW = StreamConfig(
            epoch: 1,
            displayID: 1,
            logicalWidth: 1440,
            logicalHeight: 900,
            encodedWidth: 2880,
            encodedHeight: 1800,
            scale: 2.0,
            mode: .fixed,
            hardwareEncoder: true
        )
        let encodedWithHW = try JSONEncoder().encode(HelperMessage.config(withHW))
        let dictWithHW = try XCTUnwrap(JSONSerialization.jsonObject(with: encodedWithHW) as? [String: Any])
        XCTAssertEqual(dictWithHW["hardware_encoder"] as? Bool, true)

        let withoutHW = StreamConfig(
            epoch: 2,
            displayID: 1,
            logicalWidth: 1440,
            logicalHeight: 900,
            encodedWidth: 2880,
            encodedHeight: 1800,
            scale: 2.0,
            mode: .fixed,
            hardwareEncoder: nil
        )
        let encodedWithoutHW = try JSONEncoder().encode(HelperMessage.config(withoutHW))
        let dictWithoutHW = try XCTUnwrap(JSONSerialization.jsonObject(with: encodedWithoutHW) as? [String: Any])
        XCTAssertNil(dictWithoutHW["hardware_encoder"])
    }

    func testEncoderOpensAndReadsHardwareAccelerationFlag() {
        let encoder = H264Encoder(width: 640, height: 480, fps: 60) { _ in }
        let status = encoder.open()
        defer { encoder.invalidate() }
        XCTAssertEqual(status, noErr)
        #if arch(arm64)
        XCTAssertTrue(encoder.usingHardwareAcceleration)
        #endif
    }

    func testEncoderDoesNotEmitPeriodicKeyframes() {
        let lock = NSLock()
        var frameCount = 0
        var keyframeCount = 0
        let encoder = H264Encoder(width: 320, height: 240, fps: 60) { output in
            if case let .frame(frame) = output {
                lock.lock()
                frameCount += 1
                if frame.isKeyFrame { keyframeCount += 1 }
                lock.unlock()
            }
        }
        XCTAssertEqual(encoder.open(), noErr)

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
        guard let buffer = pixelBuffer else {
            encoder.invalidate()
            return
        }

        // Encode 65 moving frames (> old 30/60-frame GOP intervals); only frame 0 should be an IDR.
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
        }
        encoder.invalidate()

        lock.lock()
        let finalFrames = frameCount
        let finalKeyframes = keyframeCount
        lock.unlock()
        XCTAssertEqual(finalFrames, 65)
        XCTAssertEqual(finalKeyframes, 1, "periodic keyframes must stay disabled")
    }
}
