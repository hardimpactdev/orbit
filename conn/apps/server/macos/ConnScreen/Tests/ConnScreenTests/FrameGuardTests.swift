import CoreMedia
import CoreVideo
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

        let summary = metrics.flushSummary(nowNanos: 2_000_000_000, hardwareEncoder: true)
        XCTAssertEqual(
            summary,
            "stats: fps=20.0 encode_p50_ms=10.0 encode_p95_ms=19.0 dropped=2 keyframes=1 mbps=1.00 hw=true"
        )

        // An idle second with no encoded frames produces no log line.
        XCTAssertNil(metrics.flushSummary(nowNanos: 3_000_000_000, hardwareEncoder: false))
    }

    func testEncoderOpensAndReadsHardwareAccelerationFlag() {
        let encoder = H264Encoder(width: 640, height: 480, fps: 60) { _ in }
        let status = encoder.open()
        defer { encoder.invalidate() }
        XCTAssertEqual(status, noErr)
        // Do not assert hardware == true: CI VMs may lack a hardware encoder.
        connLog("testEncoderOpensAndReadsHardwareAccelerationFlag: hw=\(encoder.usingHardwareAcceleration)")
    }

    func testSoftwareEncoderDeliversEachFrameWithoutNextFrame() {
        let semaphore = DispatchSemaphore(value: 0)
        let lock = NSLock()
        var delivered = 0
        let encoder = H264Encoder(width: 320, height: 240, fps: 60, preferHardware: false) { output in
            if case .frame = output {
                lock.lock()
                delivered += 1
                lock.unlock()
                semaphore.signal()
            }
        }
        XCTAssertEqual(encoder.open(), noErr)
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
            XCTAssertEqual(result, .success, "software encoder stalled on frame \(i) without a following frame")
        }

        lock.lock()
        let finalDelivered = delivered
        lock.unlock()
        XCTAssertEqual(finalDelivered, 3)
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

        // Encode 65 moving frames (1.08 s at 60 fps, well inside the 30 s backstop); only frame 0 should be an IDR.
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
        encoder.completeFrames()

        lock.lock()
        let finalFrames = frameCount
        let finalKeyframes = keyframeCount
        lock.unlock()
        XCTAssertEqual(finalFrames, 65)
        XCTAssertEqual(finalKeyframes, 1, "periodic keyframes must stay disabled within the 30 s backstop")
    }
}
