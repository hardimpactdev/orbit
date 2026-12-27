import Darwin
import Foundation

/// `launch_activate_socket` from `<launch.h>`, which Swift does not import.
@_silgen_name("launch_activate_socket")
private func connLaunchActivateSocket(
    _ name: UnsafePointer<CChar>,
    _ fds: UnsafeMutablePointer<UnsafeMutablePointer<Int32>?>,
    _ count: UnsafeMutablePointer<Int>
) -> Int32

enum SocketSetupError: Error, CustomStringConvertible {
    case unsafeDirectory(String)
    case pathTooLong(String)
    case occupied(String)
    case system(String, Int32)

    var description: String {
        switch self {
        case let .unsafeDirectory(reason): return reason
        case let .pathTooLong(path): return "socket path is too long: \(path)"
        case let .occupied(reason): return reason
        case let .system(call, code): return "\(call) failed: \(String(cString: strerror(code)))"
        }
    }
}

/// The default socket, `~/.orbit/remote-control/screen.sock`.
func defaultSocketPath() -> String {
    let home: String
    if let env = ProcessInfo.processInfo.environment["HOME"], !env.isEmpty {
        home = env
    } else {
        home = FileManager.default.homeDirectoryForCurrentUser.path
    }
    return (home as NSString).appendingPathComponent(".orbit/remote-control/screen.sock")
}

/// Accepts connections and serves one at a time. The newest connection wins: a new one
/// replaces the active one, after its held input is released.
final class SocketServer: @unchecked Sendable {
    private let socketPath: String
    private let queue = DispatchQueue(label: "dev.hardimpact.orbit.remote-control.helper.server")
    // Guarded by `queue`.
    private var listeners: [Int32] = []
    private var sources: [DispatchSourceRead] = []
    private var active: Session?
    private var nextID = 1
    /// The socket file this process created, unlinked at shutdown. Nil under launchd.
    private var ownedSocketPath: String?
    private let virtualDisplays: VirtualDisplays
    private let environment: SessionEnvironment

    init(
        socketPath: String,
        virtualDisplays: VirtualDisplays = VirtualDisplayController.shared,
        environment: SessionEnvironment = SessionEnvironment()
    ) {
        self.socketPath = socketPath
        self.virtualDisplays = virtualDisplays
        self.environment = environment
    }

    /// Takes the launchd listeners, or binds `socketPath` when launchd did not start us.
    func start() throws {
        let fds: [Int32]
        if let launchd = Self.launchdListeners("Listeners") {
            connLog("using \(launchd.count) launchd socket(s)")
            fds = launchd
        } else {
            fds = [try bindSocket(at: socketPath)]
            ownedSocketPath = socketPath
            connLog("listening on \(socketPath)")
        }
        // Host LaunchAgents provide a separate permission probe. It never starts capture
        // or takes over the viewer's session.
        let status = CommandLine.arguments.contains("--socket") ? Self.launchdListeners("Status") ?? [] : []
        queue.sync {
            for fd in fds + status {
                let flags = fcntl(fd, F_GETFL)
                if flags >= 0 { _ = fcntl(fd, F_SETFL, flags | O_NONBLOCK) }
                let source = DispatchSource.makeReadSource(fileDescriptor: fd, queue: queue)
                source.setEventHandler { [weak self] in self?.acceptReady(on: fd, statusOnly: status.contains(fd)) }
                source.resume()
                listeners.append(fd)
                sources.append(source)
            }
        }
    }

    /// Ends the active session (releasing its input), closes the listeners, removes the
    /// socket file this process created and releases any virtual display. Blocks until done.
    func shutdown() {
        queue.sync {
            if let session = active {
                active = nil
                session.terminateNow(reason: "the helper is stopping")
            }
            for source in sources { source.cancel() }
            sources.removeAll()
            for fd in listeners { close(fd) }
            listeners.removeAll()
            if let path = ownedSocketPath {
                unlink(path)
                ownedSocketPath = nil
            }
        }
        // The process exits next. A virtual display left behind would keep every other display
        // mirroring it, so remove it and wait for the main display to come back first. This
        // runs after the session's own release, which the controller queued above.
        let released = DispatchSemaphore(value: 0)
        virtualDisplays.releaseAll { released.signal() }
        released.wait()
    }

    // MARK: Accept

    private func acceptReady(on listener: Int32, statusOnly: Bool) {
        while true {
            let fd = accept(listener, nil, nil)
            if fd < 0 {
                let code = errno
                if code == EINTR { continue }
                if code != EAGAIN && code != EWOULDBLOCK && code != ECONNABORTED {
                    connLog("accept failed: \(String(cString: strerror(code)))")
                }
                return
            }
            var uid: uid_t = 0
            var gid: gid_t = 0
            guard getpeereid(fd, &uid, &gid) == 0 else {
                connLog("refused a connection: getpeereid failed: \(String(cString: strerror(errno)))")
                close(fd)
                continue
            }
            guard uid == getuid() else {
                connLog("refused a connection from uid \(uid): only uid \(getuid()) may connect")
                close(fd)
                continue
            }
            // Blocking I/O on the connection's own threads; never SIGPIPE.
            let flags = fcntl(fd, F_GETFL)
            if flags >= 0 { _ = fcntl(fd, F_SETFL, flags & ~O_NONBLOCK) }
            var one: Int32 = 1
            _ = setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &one, socklen_t(MemoryLayout<Int32>.size))
            Self.raiseBuffers(fd)
            if statusOnly {
                if let data = try? JSONEncoder().encode(Permissions.tcc()) {
                    _ = data.withUnsafeBytes { Darwin.send(fd, $0.baseAddress, $0.count, MSG_DONTWAIT) }
                }
                close(fd)
                continue
            }
            let id = nextID
            nextID += 1
            let session = Session(fd: fd, id: id, environment: environment) { [weak self] ended in
                guard let self else { return }
                self.queue.async {
                    if self.active === ended { self.active = nil }
                }
            }
            if let old = active {
                active = nil
                old.terminateNow(reason: "replaced by connection #\(id)")
            }
            active = session
            connLog("accepted connection #\(id)")
            session.start()
        }
    }

    /// A keyframe is megabytes. With macOS's 8 KiB Unix socket default the encoder's
    /// output waits on thousands of small writes.
    static let socketBuffer: Int32 = 1024 * 1024

    /// Raises both directions of a served connection's buffer to `socketBuffer`. False when
    /// the kernel refused either.
    @discardableResult
    static func raiseBuffers(_ fd: Int32) -> Bool {
        var size = socketBuffer
        let length = socklen_t(MemoryLayout<Int32>.size)
        let sent = setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &size, length) == 0
        let received = setsockopt(fd, SOL_SOCKET, SO_RCVBUF, &size, length) == 0
        if !sent || !received {
            connLog("could not raise the socket buffers: \(String(cString: strerror(errno)))")
        }
        return sent && received
    }

    // MARK: Setup

    /// The `Listeners` sockets launchd holds for this job, or nil when launchd did not start
    /// it (ESRCH) or the call failed.
    private static func launchdListeners(_ key: String) -> [Int32]? {
        var fdsPointer: UnsafeMutablePointer<Int32>?
        var count = 0
        let rc = key.withCString { name in
            connLaunchActivateSocket(name, &fdsPointer, &count)
        }
        guard rc == 0, let fdsPointer else {
            if rc != 0 && rc != ESRCH {
                connLog("launch_activate_socket failed: \(String(cString: strerror(rc))); binding the socket instead")
            }
            return nil
        }
        defer { free(fdsPointer) }
        guard count > 0 else { return nil }
        return (0..<count).map { fdsPointer[$0] }
    }

    private func bindSocket(at path: String) throws -> Int32 {
        try prepareDirectory((path as NSString).deletingLastPathComponent)
        try removeStaleSocket(at: path)

        var addr = sockaddr_un()
        let pathBytes = Array(path.utf8)
        let capacity = MemoryLayout.size(ofValue: addr.sun_path)
        guard pathBytes.count < capacity else { throw SocketSetupError.pathTooLong(path) }
        addr.sun_family = sa_family_t(AF_UNIX)
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        withUnsafeMutableBytes(of: &addr.sun_path) { buffer in
            buffer.copyBytes(from: pathBytes)
            buffer[pathBytes.count] = 0
        }

        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw SocketSetupError.system("socket", errno) }
        let oldMask = umask(0o077)
        let bound = withUnsafePointer(to: &addr) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        let bindErrno = errno
        umask(oldMask)
        guard bound == 0 else {
            close(fd)
            throw SocketSetupError.system("bind", bindErrno)
        }
        guard chmod(path, 0o600) == 0 else {
            let code = errno
            close(fd)
            unlink(path)
            throw SocketSetupError.system("chmod", code)
        }
        guard listen(fd, 8) == 0 else {
            let code = errno
            close(fd)
            unlink(path)
            throw SocketSetupError.system("listen", code)
        }
        return fd
    }

    /// Creates the socket's folder with mode 0700, and refuses one that another user owns,
    /// that others can reach, or that is not a plain folder.
    private func prepareDirectory(_ directory: String) throws {
        let parent = (directory as NSString).deletingLastPathComponent
        if mkdir(parent, 0o700) != 0 && errno != EEXIST {
            throw SocketSetupError.system("mkdir \(parent)", errno)
        }
        if mkdir(directory, 0o700) != 0 && errno != EEXIST {
            throw SocketSetupError.system("mkdir \(directory)", errno)
        }
        var st = stat()
        guard lstat(directory, &st) == 0 else {
            throw SocketSetupError.system("lstat \(directory)", errno)
        }
        guard (st.st_mode & mode_t(S_IFMT)) == mode_t(S_IFDIR) else {
            throw SocketSetupError.unsafeDirectory("\(directory) is not a folder")
        }
        guard st.st_uid == getuid() else {
            throw SocketSetupError.unsafeDirectory("\(directory) belongs to uid \(st.st_uid), not \(getuid())")
        }
        guard (st.st_mode & 0o077) == 0 else {
            let mode = String(st.st_mode & 0o777, radix: 8)
            throw SocketSetupError.unsafeDirectory("\(directory) has mode 0\(mode); it must be 0700")
        }
    }

    /// Unlinks a leftover socket file we own that nobody serves. Refuses anything else.
    private func removeStaleSocket(at path: String) throws {
        var st = stat()
        guard lstat(path, &st) == 0 else {
            if errno == ENOENT { return }
            throw SocketSetupError.system("lstat \(path)", errno)
        }
        guard (st.st_mode & mode_t(S_IFMT)) == mode_t(S_IFSOCK) else {
            throw SocketSetupError.occupied("\(path) exists and is not a socket")
        }
        guard st.st_uid == getuid() else {
            throw SocketSetupError.occupied("\(path) belongs to uid \(st.st_uid)")
        }
        if Self.socketAnswers(path) {
            throw SocketSetupError.occupied("another process serves \(path)")
        }
        guard unlink(path) == 0 else { throw SocketSetupError.system("unlink \(path)", errno) }
    }

    private static func socketAnswers(_ path: String) -> Bool {
        var addr = sockaddr_un()
        let pathBytes = Array(path.utf8)
        guard pathBytes.count < MemoryLayout.size(ofValue: addr.sun_path) else { return false }
        addr.sun_family = sa_family_t(AF_UNIX)
        addr.sun_len = UInt8(MemoryLayout<sockaddr_un>.size)
        withUnsafeMutableBytes(of: &addr.sun_path) { buffer in
            buffer.copyBytes(from: pathBytes)
            buffer[pathBytes.count] = 0
        }
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { return false }
        defer { close(fd) }
        let rc = withUnsafePointer(to: &addr) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        return rc == 0
    }
}

// MARK: - Connection

/// One accepted socket: a reader thread that decodes frames and a writer thread that drains a
/// bounded queue. `send` never blocks the caller.
///
/// Video backpressure: when more than `maxQueuedVideoFrames` or `maxQueuedVideoBytes` of video
/// wait, delta frames are dropped until the next IDR, and `onBackpressure` asks for one. An IDR
/// that arrives while video is backed up replaces the queued video. JSON and `avcC` frames are
/// never dropped; if everything queued passes `maxQueuedBytes`, the peer is stuck and the
/// connection closes.
final class Connection: @unchecked Sendable {
    enum Kind {
        case json, avcConfig, keyFrame, deltaFrame

        var isAccessUnit: Bool { self == .keyFrame || self == .deltaFrame }
    }

    private struct Item {
        let kind: Kind
        let data: Data
    }

    static let maxQueuedVideoFrames = 8
    static let maxQueuedVideoBytes = 8 * 1024 * 1024
    static let maxQueuedBytes = 64 * 1024 * 1024

    let id: Int
    private let fd: Int32
    private let onFrame: (FrameDecoder.Frame) -> Void
    private let onClose: (String) -> Void
    private let onBackpressure: () -> Void

    private let cond = NSCondition()
    // Guarded by `cond`.
    private var items: [Item] = []
    private var head = 0
    private var queuedBytes = 0
    private var queuedVideoFrames = 0
    private var queuedVideoBytes = 0
    private var droppingDeltas = false
    private var closed = false
    private var liveThreads = 0

    init(
        fd: Int32,
        id: Int,
        onFrame: @escaping (FrameDecoder.Frame) -> Void,
        onClose: @escaping (String) -> Void,
        onBackpressure: @escaping () -> Void
    ) {
        self.fd = fd
        self.id = id
        self.onFrame = onFrame
        self.onClose = onClose
        self.onBackpressure = onBackpressure
    }

    func start() {
        cond.lock()
        liveThreads = 2
        cond.unlock()
        let reader = Thread { [self] in readLoop() }
        reader.name = "Remote Control reader #\(id)"
        reader.qualityOfService = .userInteractive
        let writer = Thread { [self] in writeLoop() }
        writer.name = "Remote Control writer #\(id)"
        writer.qualityOfService = .userInteractive
        reader.start()
        writer.start()
    }

    /// Closes the connection. Queued frames are discarded. Safe to call more than once.
    func close(reason: String) {
        cond.lock()
        let first = markClosedLocked()
        cond.unlock()
        if first { onClose(reason) }
    }

    func sendJSON(_ message: HelperMessage) {
        guard let frame = Framing.json(message) else {
            connLog("connection #\(id): a JSON message did not encode or exceeds 16 MiB; dropped")
            return
        }
        send(.json, frame: frame)
    }

    /// Queues a complete frame (length prefix included).
    func send(_ kind: Kind, frame: Data) {
        var askForKeyframe = false
        var overflow = false
        cond.lock()
        defer {
            cond.unlock()
            if askForKeyframe { onBackpressure() }
            if overflow { close(reason: "the peer stopped reading; over 64 MiB queued") }
        }
        guard !closed else { return }
        let videoBackedUp = queuedVideoFrames >= Self.maxQueuedVideoFrames
            || queuedVideoBytes >= Self.maxQueuedVideoBytes
        switch kind {
        case .deltaFrame:
            if droppingDeltas { return }
            if videoBackedUp {
                droppingDeltas = true
                askForKeyframe = true
                return
            }
        case .keyFrame:
            droppingDeltas = false
            if videoBackedUp { purgeQueuedVideoLocked() }
        case .json, .avcConfig:
            break
        }
        if queuedBytes + frame.count > Self.maxQueuedBytes {
            overflow = true
            return
        }
        items.append(Item(kind: kind, data: frame))
        queuedBytes += frame.count
        if kind.isAccessUnit {
            queuedVideoFrames += 1
            queuedVideoBytes += frame.count
        }
        cond.signal()
    }

    // MARK: Threads

    private func readLoop() {
        var decoder = FrameDecoder()
        var chunk = [UInt8](repeating: 0, count: 64 * 1024)
        var reason = "the peer closed the connection"
        reading: while true {
            let n = chunk.withUnsafeMutableBytes { read(fd, $0.baseAddress, $0.count) }
            if n == 0 { break }
            if n < 0 {
                if errno == EINTR { continue }
                reason = "read failed: \(String(cString: strerror(errno)))"
                break
            }
            chunk.withUnsafeBytes { decoder.append(UnsafeRawBufferPointer(rebasing: $0[0..<n])) }
            do {
                while let frame = try decoder.next() {
                    onFrame(frame)
                }
            } catch {
                reason = "refused a frame: \(error)"
                break reading
            }
        }
        close(reason: reason)
        threadExited()
    }

    private func writeLoop() {
        while true {
            cond.lock()
            while head == items.count && !closed {
                cond.wait()
            }
            if closed {
                cond.unlock()
                break
            }
            let item = items[head]
            head += 1
            queuedBytes -= item.data.count
            if item.kind.isAccessUnit {
                queuedVideoFrames -= 1
                queuedVideoBytes -= item.data.count
            }
            if head == items.count {
                items.removeAll(keepingCapacity: true)
                head = 0
            } else if head >= 64 && head * 2 >= items.count {
                items.removeFirst(head)
                head = 0
            }
            cond.unlock()
            if let failure = writeAll(item.data) {
                close(reason: failure)
                break
            }
        }
        threadExited()
    }

    /// Writes all of `data`, or returns why it could not.
    private func writeAll(_ data: Data) -> String? {
        data.withUnsafeBytes { (buffer: UnsafeRawBufferPointer) -> String? in
            guard let base = buffer.baseAddress else { return nil }
            var offset = 0
            while offset < buffer.count {
                let n = write(fd, base + offset, buffer.count - offset)
                if n < 0 {
                    if errno == EINTR { continue }
                    return "write failed: \(String(cString: strerror(errno)))"
                }
                offset += n
            }
            return nil
        }
    }

    // MARK: Locked helpers

    /// Returns true on the first close. Wakes both threads: `shutdown` ends a blocked read.
    private func markClosedLocked() -> Bool {
        guard !closed else { return false }
        closed = true
        items.removeAll()
        head = 0
        queuedBytes = 0
        queuedVideoFrames = 0
        queuedVideoBytes = 0
        _ = Darwin.shutdown(fd, SHUT_RDWR)
        cond.broadcast()
        return true
    }

    private func purgeQueuedVideoLocked() {
        if head > 0 {
            items.removeFirst(head)
            head = 0
        }
        items.removeAll { $0.kind.isAccessUnit }
        queuedBytes = items.reduce(0) { $0 + $1.data.count }
        queuedVideoFrames = 0
        queuedVideoBytes = 0
    }

    /// The last thread out closes the descriptor, so it is never reused while one still uses it.
    private func threadExited() {
        cond.lock()
        liveThreads -= 1
        let last = liveThreads == 0
        cond.unlock()
        if last { Darwin.close(fd) }
    }
}
