import CoreVideo
import Darwin
import IOKit.pwr_mgt
import ScreenCaptureKit
import XCTest
@testable import OrbitRemoteControlHelper

/// Sessions over a real socket, with a fake Mac behind them: which power assertions they take
/// and release, and which lock state they report.
final class DisplayAwakeTests: XCTestCase {
    private static let displaySleep = "PreventUserIdleDisplaySleep"

    // MARK: Power

    func testConnectWakesAndHoldsTheDisplayUntilDisconnect() throws {
        let mac = try FakeMac()
        let viewer = try mac.connect()
        _ = try viewer.hello()
        XCTAssertEqual(mac.power.taken, ["UserIsActive", Self.displaySleep], "no system sleep assertion")
        XCTAssertEqual(mac.power.releases, [])

        viewer.disconnect()
        mac.waitUntil("the display is given back") { mac.power.active.isEmpty }
        XCTAssertEqual(mac.power.releases.sorted(), [1, 2], "each released once")
    }

    /// The service's readiness check connects and hangs up: nobody watches, so nothing wakes.
    func testAConnectionThatSaysNothingWakesNothing() throws {
        let mac = try FakeMac()
        let probe = try mac.connect(asViewer: false)
        // Ends the probe's session, which was accepted before.
        let viewer = try mac.connect()
        _ = try viewer.hello()
        XCTAssertEqual(mac.power.taken.count, 2, "the viewer's alone")
        probe.disconnect()

        let quiet = try FakeMac()
        try quiet.connect(asViewer: false).disconnect()
        quiet.server.shutdown()
        XCTAssertEqual(quiet.power.taken, [])
        XCTAssertEqual(quiet.power.releases, [])
    }

    /// The service gives each viewer a connection of its own, so this is every takeover.
    func testTakeoverReleasesTheOldSessionsAssertions() throws {
        let mac = try FakeMac()
        let first = try mac.connect()
        _ = try first.hello()
        let second = try mac.connect()
        _ = try second.hello()
        XCTAssertEqual(mac.power.releases.sorted(), [1, 2], "the first session's, once")
        XCTAssertEqual(mac.power.active, [3, 4], "the second session's")
        XCTAssertEqual(mac.power.taken.filter { $0 == Self.displaySleep }.count, 2, "one each")
    }

    func testPauseReleasesAndResumeTakesAgain() throws {
        let mac = try FakeMac()
        let viewer = try mac.connect()
        _ = try viewer.hello()
        // A resume without a pause takes nothing more.
        try viewer.send("resume")
        _ = try viewer.sync()
        XCTAssertEqual(mac.power.active, [1, 2])

        try viewer.send("pause")
        try viewer.send("pause")
        _ = try viewer.sync()
        XCTAssertEqual(mac.power.releases.sorted(), [1, 2], "each released once")

        try viewer.send("resume")
        _ = try viewer.sync()
        XCTAssertEqual(mac.power.active, [3, 4], "the display is woken and held again")

        try viewer.send("pause")
        _ = try viewer.sync()
        viewer.disconnect()
        mac.waitUntil("the session ends") { mac.lock.observers == 0 }
        XCTAssertEqual(mac.power.releases.sorted(), [1, 2, 3, 4], "nothing twice")
    }

    /// launchd's SIGTERM ends in `SocketServer.shutdown`, then `exit`.
    func testShutdownReleasesBeforeItReturns() throws {
        let mac = try FakeMac()
        let viewer = try mac.connect()
        _ = try viewer.hello()
        mac.server.shutdown()
        XCTAssertEqual(mac.power.releases.sorted(), [1, 2])
    }

    func testAFailedStartReleases() throws {
        // No encoder: video fails and the session ends by itself.
        let broken = try FakeMac(encoder: false)
        let viewer = try broken.connect()
        _ = try viewer.hello()
        broken.waitUntil("the failed session ends") { broken.lock.observers == 0 }
        XCTAssertEqual(broken.power.releases.sorted(), [1, 2])

        // No usable display, whether the viewer asks for a virtual one or not: the same, and
        // without the viewer hanging up.
        for mode in ["dynamic", "fixed"] {
            let dark = try FakeMac(display: false)
            let viewer = try dark.connect()
            _ = try viewer.hello()
            try viewer.send("configure", ["mode": mode, "logical_width": 800, "logical_height": 600])
            dark.waitUntil("the \(mode) session ends") { dark.lock.observers == 0 }
            XCTAssertEqual(dark.power.releases.sorted(), [1, 2], mode)
        }

        // No Screen Recording: the session serves input, but nobody watches, also after a resume.
        let blind = try FakeMac(captureAllowed: false)
        let typist = try blind.connect()
        _ = try typist.hello()
        _ = try typist.sync()
        XCTAssertEqual(blind.power.releases.sorted(), [1, 2])
        try typist.send("pause")
        try typist.send("resume")
        _ = try typist.sync()
        XCTAssertEqual(blind.power.active, [])
        XCTAssertEqual(blind.power.taken.count, 2)
    }

    /// Asks powerd what this process holds. Opt-in: it turns the display on.
    func testSystemAssertionsAreOnlyForTheDisplay() throws {
        guard ProcessInfo.processInfo.environment["ORBIT_TEST_POWER"] == "1" else {
            throw XCTSkip("set ORBIT_TEST_POWER=1")
        }
        func held() -> Set<String> {
            var all: Unmanaged<CFDictionary>?
            XCTAssertEqual(IOPMCopyAssertionsByProcess(&all), kIOReturnSuccess)
            let byProcess = all?.takeRetainedValue() as? [NSNumber: [[String: Any]]] ?? [:]
            let mine = byProcess[NSNumber(value: getpid())] ?? []
            return Set(mine.compactMap { $0[kIOPMAssertionTypeKey] as? String })
        }
        let before = held()
        let power = DisplayPower(SystemPowerAssertions())
        power.hold()
        XCTAssertEqual(held().subtracting(before), ["UserIsActive", Self.displaySleep])
        power.release()
        XCTAssertEqual(held(), before)
    }

    // MARK: Lock state

    /// A sleeping display's lock shield clears after the wake: the viewer never hears "locked".
    func testAShieldThatClearsAfterTheWakeIsNotReported() throws {
        let mac = try FakeMac(locked: true, settle: .seconds(60))
        let viewer = try mac.connect()
        mac.waitUntil("the display is woken") { mac.power.active == [1, 2] }
        XCTAssertEqual(try viewer.sync(), [], "nothing is claimed before the wake settles")
        mac.lock.set(false)
        XCTAssertFalse(try viewer.hello(), "the first hello")
        XCTAssertEqual(try viewer.sync(), [], "and the only one")
    }

    func testAMacThatStaysLockedAfterTheWakeIsReportedLocked() throws {
        let mac = try FakeMac(locked: true, settle: .milliseconds(100))
        let viewer = try mac.connect()
        XCTAssertTrue(try viewer.hello())
        XCTAssertEqual(try viewer.sync(), [])
    }

    func testLocksAndUnlocksAreReportedOnceEach() throws {
        let mac = try FakeMac()
        let viewer = try mac.connect()
        XCTAssertFalse(try viewer.hello())
        mac.lock.set(true)
        XCTAssertTrue(try viewer.hello())
        mac.lock.set(true)
        XCTAssertEqual(try viewer.sync(), [], "no change, no hello")
        mac.lock.set(false)
        XCTAssertFalse(try viewer.hello())
        XCTAssertEqual(try viewer.sync(), [])
    }

    /// The display may sleep while paused, which looks like a lock.
    func testAPausedSessionReportsALockOnlyOnceItOutlastsTheResume() throws {
        let mac = try FakeMac(settle: .milliseconds(300))
        let viewer = try mac.connect()
        XCTAssertFalse(try viewer.hello())
        try viewer.send("pause")
        _ = try viewer.sync()
        mac.lock.set(true)
        XCTAssertEqual(try viewer.sync(), [], "not while paused")
        try viewer.send("resume")
        XCTAssertEqual(try viewer.sync(), [], "not before the wake settles")
        XCTAssertTrue(try viewer.hello(), "a real lock is still there after it")

        // An unlock is reported while paused too, so a viewer that takes over hears it.
        try viewer.send("pause")
        _ = try viewer.sync()
        mac.lock.set(false)
        XCTAssertFalse(try viewer.hello())
    }

    /// The Mac really locks while the viewer is parked, then another takes over: the first thing
    /// the new viewer hears is that it is locked.
    func testATakeoverOfAPausedSessionFirstHearsTheCurrentLock() throws {
        let mac = try FakeMac(settle: .milliseconds(100))
        let first = try mac.connect()
        XCTAssertFalse(try first.hello())
        try first.send("pause")
        _ = try first.sync()
        mac.lock.set(true)
        XCTAssertEqual(try first.sync(), [], "not while paused")

        let second = try mac.connect()
        XCTAssertTrue(try second.hello())
        XCTAssertEqual(try second.sync(), [])
        XCTAssertEqual(mac.power.active, [3, 4], "woken and held for the new viewer")
    }

    // MARK: Fakes

    /// A helper serving a socket in a folder of its own.
    private final class FakeMac {
        let power = Power()
        let lock: Lock
        let server: SocketServer
        private let folder: String
        private let path: String

        init(
            locked: Bool = false,
            settle: DispatchTimeInterval = .seconds(60),
            captureAllowed: Bool = true,
            encoder: Bool = true,
            display: Bool = true
        ) throws {
            lock = Lock(locked)
            folder = NSTemporaryDirectory() + "awake-\(UUID().uuidString.prefix(8))"
            path = folder + "/s.sock"
            server = SocketServer(
                socketPath: path,
                virtualDisplays: Displays(),
                environment: SessionEnvironment(
                    power: power,
                    lock: lock,
                    lockSettleTime: settle,
                    captureAllowed: { captureAllowed },
                    makePipeline: { queue, owner in
                        VideoPipeline(
                            queue: queue,
                            owner: owner,
                            encoderFactory: { codec, _, _, _, _ in encoder ? (Encoder(codec), noErr) : (nil, -1) },
                            displayProvider: { _ in
                                guard display else { return nil }
                                return DisplayGeometry(
                                    id: 1, logicalWidth: 1440, logicalHeight: 900, pixelWidth: 2880, pixelHeight: 1800
                                )
                            },
                            virtualDisplays: Displays(),
                            captureFactory: { _, _ in Capture() }
                        )
                    }
                )
            )
            try server.start()
        }

        deinit {
            server.shutdown()
            try? FileManager.default.removeItem(atPath: folder)
        }

        func connect(asViewer: Bool = true) throws -> Viewer {
            let viewer = try Viewer(path)
            if asViewer { try viewer.send("release_all") }
            return viewer
        }

        func waitUntil(_ what: String, _ condition: () -> Bool) {
            let deadline = Date().addingTimeInterval(5)
            while !condition() {
                if Date() >= deadline { return XCTFail("timed out waiting until \(what)") }
                Thread.sleep(forTimeInterval: 0.005)
            }
        }
    }

    /// The service's side of the socket.
    private final class Viewer {
        private struct Closed: Error {}
        private let fd: Int32
        private var decoder = FrameDecoder()
        private var pings = 0
        private var open = true

        init(_ path: String) throws {
            fd = socket(AF_UNIX, SOCK_STREAM, 0)
            var timeout = timeval(tv_sec: 5, tv_usec: 0)
            setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, socklen_t(MemoryLayout<timeval>.size))
            var one: Int32 = 1
            setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
            var address = sockaddr_un()
            address.sun_family = sa_family_t(AF_UNIX)
            withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: Array(path.utf8)) }
            let result = withUnsafePointer(to: &address) {
                $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                    Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
                }
            }
            guard result == 0 else { throw Closed() }
        }

        deinit { disconnect() }

        func disconnect() {
            if open { close(fd) }
            open = false
        }

        func send(_ type: String, _ fields: [String: Any] = [:]) throws {
            let message = fields.merging(["type": type]) { $1 }
            let frame = try XCTUnwrap(Framing.frame(.json, payload: try JSONSerialization.data(withJSONObject: message)))
            guard frame.withUnsafeBytes({ write(fd, $0.baseAddress, $0.count) }) == frame.count else { throw Closed() }
        }

        /// `screen_locked` of the next `hello`.
        func hello() throws -> Bool {
            while true {
                let message = try next()
                if message["type"] as? String == "hello" { return try XCTUnwrap(message["screen_locked"] as? Bool) }
            }
        }

        /// Waits until the session acted on everything sent so far, and on a lock change set
        /// before. Returns `screen_locked` of each `hello` that came meanwhile.
        func sync() throws -> [Bool] {
            pings += 1
            try send("ping", ["ts": pings])
            var hellos: [Bool] = []
            while true {
                let message = try next()
                switch message["type"] as? String {
                case "hello": hellos.append(try XCTUnwrap(message["screen_locked"] as? Bool))
                case "pong" where message["ts"] as? Int == pings: return hellos
                default: break
                }
            }
        }

        private func next() throws -> [String: Any] {
            while true {
                if let frame = try decoder.next() {
                    guard frame.tag == .json else { continue }
                    return try XCTUnwrap(try JSONSerialization.jsonObject(with: frame.payload) as? [String: Any])
                }
                var chunk = [UInt8](repeating: 0, count: 4096)
                let count = read(fd, &chunk, chunk.count)
                guard count > 0 else { throw Closed() }
                chunk.withUnsafeBytes { decoder.append(UnsafeRawBufferPointer(rebasing: $0[0..<count])) }
            }
        }
    }

    private final class Power: PowerAssertions {
        private let mutex = NSLock()
        private var _taken: [String] = []
        private var _releases: [IOPMAssertionID] = []

        /// The type of each assertion taken; its ID is its position from 1.
        var taken: [String] { mutex.withLock { _taken } }
        var releases: [IOPMAssertionID] { mutex.withLock { _releases } }
        var active: Set<IOPMAssertionID> {
            mutex.withLock { Set((0..<_taken.count).map { IOPMAssertionID($0 + 1) }).subtracting(_releases) }
        }

        func declareUserActivity() -> IOPMAssertionID? { take("UserIsActive") }

        func take(_ type: String) -> IOPMAssertionID? {
            mutex.withLock {
                _taken.append(type)
                return IOPMAssertionID(_taken.count)
            }
        }

        func release(_ id: IOPMAssertionID) { mutex.withLock { _releases.append(id) } }
    }

    private final class Lock: ScreenLockSource {
        private final class Token {
            let onEnd: () -> Void
            init(_ onEnd: @escaping () -> Void) { self.onEnd = onEnd }
            deinit { onEnd() }
        }

        private let mutex = NSLock()
        private var locked: Bool
        private var callbacks: [UUID: () -> Void] = [:]

        init(_ locked: Bool) { self.locked = locked }

        var observers: Int { mutex.withLock { callbacks.count } }

        func isLocked() -> Bool { mutex.withLock { locked } }

        func set(_ next: Bool) {
            let notify = mutex.withLock {
                locked = next
                return Array(callbacks.values)
            }
            notify.forEach { $0() }
        }

        func observe(_ onChange: @escaping () -> Void) -> AnyObject {
            let id = UUID()
            mutex.withLock { callbacks[id] = onChange }
            return Token { [weak self] in
                guard let self else { return }
                self.mutex.withLock { self.callbacks[id] = nil }
            }
        }
    }

    private final class Encoder: FrameEncoder {
        let codec: VideoCodec
        let usingHardwareAcceleration = true
        init(_ codec: VideoCodec) { self.codec = codec }
        func encode(_ pixelBuffer: CVPixelBuffer, pts: CMTime, forceKeyFrame: Bool) -> OSStatus { noErr }
        func invalidate() {}
    }

    private final class Capture: DisplayCapture, @unchecked Sendable {
        func start(displayID: CGDirectDisplayID, configuration: SCStreamConfiguration, queue: DispatchQueue) async throws {}
        func update(_ configuration: SCStreamConfiguration) async throws {}
        func stop() async {}
    }

    private final class Displays: VirtualDisplays {
        func acquire(
            owner: Int,
            width: Int,
            height: Int,
            completion: @escaping (Result<VirtualDisplayController.Ready, VirtualDisplayController.Failure>) -> Void
        ) {
            completion(.failure(.unavailable))
        }

        func release(owner: Int, completion: (() -> Void)?) { completion?() }
        func releaseAll(completion: @escaping () -> Void) { completion() }
        func whenIdle(_ body: @escaping () -> Void) { body() }
    }
}
