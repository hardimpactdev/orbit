import XCTest
@testable import OrbitRemoteControlHelper

/// launchd stops the helper with SIGTERM, which ends in `SocketServer.shutdown` and `exit`.
final class ShutdownTests: XCTestCase {
    private final class RecordingDisplays: VirtualDisplays {
        private let queue = DispatchQueue(label: "test.displays")
        var releasedAll = 0

        func acquire(
            owner: Int,
            width: Int,
            height: Int,
            completion: @escaping (Result<VirtualDisplayController.Ready, VirtualDisplayController.Failure>) -> Void
        ) {
            completion(.failure(.unavailable))
        }

        func release(owner: Int, completion: (() -> Void)?) { completion?() }

        func releaseAll(completion: @escaping () -> Void) {
            // Asynchronous, like the real controller: shutdown must wait for it.
            queue.asyncAfter(deadline: .now() + 0.05) { [self] in
                releasedAll += 1
                completion()
            }
        }

        func whenIdle(_ body: @escaping () -> Void) { queue.async(execute: body) }
    }

    func testShutdownReleasesTheVirtualDisplayBeforeReturning() {
        let displays = RecordingDisplays()
        let path = NSTemporaryDirectory() + "shutdown-\(getpid()).sock"
        let server = SocketServer(socketPath: path, virtualDisplays: displays)
        server.shutdown()
        XCTAssertEqual(displays.releasedAll, 1, "the display is gone before the helper exits")
    }
}

/// Served connections carry megabyte keyframes: their buffers are raised well past macOS's
/// 8 KiB Unix socket default.
final class SocketBufferTests: XCTestCase {
    func testServedConnectionBuffersAreAtLeast512KiB() throws {
        var fds: [Int32] = [0, 0]
        XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM, 0, &fds), 0)
        defer { fds.forEach { close($0) } }
        XCTAssertTrue(SocketServer.raiseBuffers(fds[0]))
        for option in [SO_SNDBUF, SO_RCVBUF] {
            var size: Int32 = 0
            var length = socklen_t(MemoryLayout<Int32>.size)
            XCTAssertEqual(getsockopt(fds[0], SOL_SOCKET, option, &size, &length), 0)
            XCTAssertGreaterThanOrEqual(size, 512 * 1024, "option \(option)")
            XCTAssertLessThanOrEqual(size, 2 * 1024 * 1024)
        }
    }
}
